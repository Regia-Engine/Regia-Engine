# Introduction

The Regia Engine Manual. It covers making a game with Regia Engine, from installing the tools to shipping
a packaged build. It starts with the ideas the engine is built on, walks through a first project,
explains each fundamental concept and every engine system in turn, then builds a small 3D game
step by step. The reference chapters at the end list the command-line tools, the content formats,
the render settings and every agent-protocol method.

## Where to start

<!-- index: Where to start -->

Three doors. Each one is a short list. The [feature catalog](manual/catalog.md) says whether a
feature is in this version. The [glossary](manual/glossary.md) and the [index](manual/index.md)
are the map of terms.

- **A person making a game.** [Install the tools](start/install.md), follow the
  [quickstart](start/quickstart-human.md) through a running game, then the longer
  [first project](getting-started.md) and the [editor tour](start/editor-tour.md).
- **A programmer linking the crates.** The crate table under
  [What Regia Engine is](#what-regia-engine-is), then
  [App, plugins and schedules](fundamentals/app-and-plugins.md) and
  [The ECS](fundamentals/ecs.md). A game is a Rust crate that path-depends on this checkout.
- **An agent driving a project.** The [agent quickstart](start/quickstart-agent.md) (stdio MCP,
  the HTTP option, and one worked call), then
  [Agent protocol and MCP](user-guide/agent-protocol.md) and the
  [method reference](reference/agent-methods.md).

## What Regia Engine is

Regia Engine is a 3D game engine with Rust engine, editor and gameplay APIs. Shaders are WGSL;
media codecs and the opt-in Lua runtime can use native dependencies. A game is a Rust crate:
you write gameplay as ECS systems and components, author levels, prefabs, materials and UI as text files,
and the engine supplies the rest: a window and input on every platform, a physically based
renderer, physics, animation, audio, runtime UI, navigation, a gameplay framework, an editor with
play-in-editor and code hot reload, and the tooling to cook and package the result.

The engine is built as a set of crates around an Entity Component System (`bevy_ecs`, behind
Regia Engine's own `regia_ecs` facade). The pieces you will meet most often:

| Crate | What it gives you |
|---|---|
| `regia` | The umbrella: `regia::run`, `DefaultPlugins`, the prelude |
| `regia_app` | `App`, `Plugin`, schedules, time, the fixed timestep |
| `regia_scene` | `Transform`, hierarchy, levels and prefabs |
| `regia_render` | The renderer, cameras, lights, render profiles |
| `regia_asset` | The asset server, cooked data, `.fpak` archives |
| `regia_framework` | Players, characters, cameras, game rules, scripts, settings, save games, the sim bridge |
| `regia_physics` | Rigid bodies, colliders, queries (rapier underneath) |
| `regia_animation`, `regia_audio`, `regia_ui`, `regia_input` | Animation, audio, runtime UI, input |
| `regia_terrain`, `regia_vfx`, `regia_matgraph` | Terrain and scatter, particles and decals, material graphs |
| `regia_nav`, `regia_ai` | Navmeshes and pathfinding, behavior trees |
| `regia_agent` | The agent protocol server |
| `regia_editor`, `regia_cli` | The editor (`regia-editor`) and the command-line tool (`regia`) |

## Design goals

- **Agent-native.** Every capability a human has in the editor is also available to an AI agent
  through a typed, documented, testable protocol (JSON-RPC, and MCP through `regia mcp`).
  Agents query and edit the scene, load assets, take screenshots, step the simulation, inject
  input and assert on the result. Editor edits that support undo use the shared undo stack;
  runtime actions such as advancing frames or quitting have their own effects. Authored scene and
  graph documents use diffable text; cooked meshes, textures and packed assets are binary. See
  [Agent protocol and MCP](user-guide/agent-protocol.md).
- **Rust first.** Engine, editor, tools and gameplay are all Rust: behavior is Rust code that
  hot reloads into the running editor ([Hot reload](user-guide/hot-reload.md)). The one scripting
  option is opt-in: sandboxed Lua 5.1 mods behind the `lua` feature, for games that want
  player-made content ([Lua mods](agents/lua-mods.md)). Shaders are WGSL.
- **Data you can read.** Levels, prefabs, materials, UI, animation graphs, VFX and audio cues are
  canonical RON. Saving an unchanged file is byte-identical, so `git diff` shows exactly what
  changed. These formats are versioned and frozen: a format only changes together with a
  migrator ([Content formats](reference/formats.md)).
- **One architecture from phones to high-end desktops.** Quality scales through render
  profiles, from Mobile Low to Desktop Ultra plus a Steam Deck profile, not through separate
  renderers ([Render profiles](reference/render-profiles.md)).
- **Physically based by default.** Lights are in lux and candela, the camera is exposed in EV100,
  the display transform is AgX. Get the light levels right and the image follows
  ([The default look](user-guide/default-look.md)).
- **Reproducible tests.** A fixed timestep, manual time stepping and an offscreen renderer
  support controlled agent tests. Image goldens use the same scene, inputs, seed, render settings
  and reference backend (lavapipe); matching the timestep alone does not guarantee identical
  pixels on different GPU backends. See [Golden images](agents/goldens.md).
- **Driven by a game project.** *Direct Order 27* drives a large part of
  the feature set and its priorities: terrain, atmosphere and the sim bridge exist because that
  game needs them.

## Platforms

| Platform | Runtime | Editor | Graphics backend |
|---|---|---|---|
| Linux x86_64 (Wayland and X11), including Steam Deck | yes | yes | Vulkan |
| Windows 10/11 x86_64 | yes | yes | DX12 or Vulkan |
| Android arm64-v8a | yes | no | Vulkan |
| [macOS](user-guide/macos.md) (Apple Silicon, macOS 13+; a shipping platform, ADR-8821; packaged by `crates/regia_cli/src/commands/package_macos.rs`) | yes | yes | Metal |

The renderer runs on `wgpu`; it never falls back to OpenGL. Every engine change is built for
Linux, Windows, Android, and macOS (Apple Silicon, macOS 13+, built and tested on a Mac; ADR-8821,
`crates/regia_cli/src/commands/package_macos.rs`).
macOS builds target `aarch64-apple-darwin`; Intel and universal binaries are not supported.

Packaging produces a Linux `tar.gz` or AppImage, a Windows `zip`, an Android APK or AAB, and,
on a Mac, a macOS `.app` in a `.dmg` (dedicated-server packages stay Linux and Windows), plus a
Steam depot layout where supported ([Packaging](user-guide/packaging.md)). Mac packages are ad-hoc signed and not notarized until
Developer ID signing is available; see [macOS](user-guide/macos.md) for packaging and
[Installing a game on a Mac](user-guide/install-macos.md) for the player's approval steps.
Platform support does not replace release verification: remaining checks and measured results
belong to the release's platform reports.

## How this manual is organized

1. **Getting started**: install the tools, create a project, tour the editor, run and package
   your game. The two quickstarts are the short paths; the first-project chapter is the longer tour.
2. **Using this manual**: the [feature catalog](manual/catalog.md), the
   [glossary](manual/glossary.md), the [index](manual/index.md),
   [troubleshooting](manual/troubleshooting.md), the [FAQ](manual/faq.md),
   [known limits](manual/known-issues.md), [upgrade notes](manual/upgrade.md), and
   [how to print](manual/print.md).
3. **Fundamentals**: the ECS, apps and plugins, scenes, assets and the cook, reflection, input.
   Read these in order; every later chapter assumes them.
4. **Engine systems**: one chapter per system: rendering, materials, terrain, lighting, VFX,
   physics, animation, audio, UI, navigation and AI, the gameplay framework, the sim bridge, hot
   reload, the editor, the agent protocol, packaging, and profiling.
5. **Tutorials**: build a small third-person game from the template, then study the arena sample
   (bots, weapons, match rules) and test it through the agent protocol.
6. **Reference**: CLI, content formats with their versions and migrators, render settings, and
   every agent method.
7. **Agent guide**: task-oriented pages for AI agents driving the protocol. The same pages are
   the exact method parameters and examples.

Runnable code blocks marked `rust` in this book are compiled against the engine by
`cargo xtask book-check`; blocks marked `rust,ignore` are illustrative fragments or require
the reader's project and are excluded from that compilation. RON blocks that name a format
(`ron,material`, `ron,ui`, …) are parsed by that format's real loader. The same check runs
`agent-coverage`: every method the agent dispatcher registers has a schema entry, a bundled guide
topic, a row in the coverage map, a mention on its guide page, and a test that calls it.
`cargo xtask agent-examples` checks the
agent examples' schema shapes separately; it skips editor-only methods and marked fragments.
It does not execute each example. Clean-machine installs, device passes and owner reviews
require their recorded sessions. Features that are specified but not built yet are marked
**planned** with the specification section that describes them.

## Conventions used here

- `console` blocks show shell commands, with `$` before each command you type.
- Paths such as `docs/specs/13-renderer.md` refer to the engine repository; `book/` pages link to
  each other.
- Component names are nouns (`RigidBody`, `PointLight`), systems are verb phrases
  (`propagate_transforms`), plugins end in `Plugin`.
- Units are SI: meters, seconds, kilograms, radians in code (degrees only where a field says so),
  lux for illuminance, EV100 for exposure.

## Getting help

The engine's specifications live under `docs/specs/`, design decisions in `docs/decisions.md`,
and the rationale for each algorithm, with its public source, in `docs/provenance.md`. When the
manual and the code disagree, the code wins. File the page.
