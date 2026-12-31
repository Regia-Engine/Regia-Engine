# IDE debug files (`editor.ide_files`)

ADR-13414. **Tools ▸ Write IDE debug files** (or `editor.ide_files`) writes the workspace and debug-launch files of
the common desktop IDEs into the open project, so the IDE builds the game and starts it under its debugger in one
step, or attaches its debugger to a game that is already running (a [launch](editor-launch.md), say). The editor
does not edit code itself: [Open code editor](code.md) and these files hand the game crate to the IDE.

## The game target

The files build and debug the project's game binary, the same package a standalone launch builds: the `[package]`
of the root `Cargo.toml`, else (a workspace root) of `launcher/Cargo.toml`. The binary is that manifest's first
`[[bin]]`, else the package name. A project with neither is refused with `ide_files_no_game`.

## The files

| IDE family (`ides`) | File | What it holds |
|---|---|---|
| `vscode` (VS Code and editors that read its `.vscode` folder) | `.vscode/launch.json` | `Regia: debug <binary>`: builds with `cargo build --package <package> --bin <binary>` and starts the binary under the CodeLLDB debugger, in the project folder. `Regia: attach to <binary>`: picks a running process and attaches to it. On Windows hosts also `Regia: debug <binary> (Visual Studio debugger)`, which runs the build task first. |
| | `.vscode/tasks.json` | `Regia: build <binary>`, the cargo build, with the Rust problem matcher, in the build group. |
| | `.vscode/extensions.json` | Recommends the rust-analyzer and CodeLLDB extensions. |
| `zed` | `.zed/debug.json` | `Regia: debug <binary>`: the cargo build, then the binary under CodeLLDB. |
| `jetbrains` (IDEs with the Rust plugin) | `.run/regia-<binary>.run.xml` | A shared cargo run configuration, `run --package <package> --bin <binary>` in the project folder; the IDE's Debug button starts it under its debugger. |

The files hold no absolute paths: they use the IDE's own project-folder variables, so they can be committed and work
on every developer's machine.

## Running it again

A second run keeps what the project's developers added. JSON files are **merged**: the entries above are found by
their `name` (tasks and Zed scenarios: `label`) and replaced in place, missing ones are appended, and every other
entry and key is kept. A file whose merged text is what it already holds is not written (`unchanged`). Writes are
atomic.

A file is **skipped**, with a reason, and left untouched, when it has comments (JSON with comments, which a rewrite
would drop), when it is not JSON or not shaped as the IDE reads it, or (the JetBrains file) when it differs from what
the editor would write. `overwrite: true` merges the commented file without its comments and replaces the others.

The files are project files, not a document: writing them is never on the undo stack.

## The method

`editor.ide_files { ides?, overwrite?, dry_run? }` needs the `build` permission (the files make an IDE run commands).

| Param | Values | What it does |
|---|---|---|
| `ides` | array of `vscode`, `zed`, `jetbrains` | The IDE families to write; default all three. |
| `overwrite` | `false` (default), `true` | Merge commented files and replace skipped ones (see above). |
| `dry_run` | `false` (default), `true` | Answer what would happen; write nothing. |

The answer: `package`, `binary`, `manifest` (the manifest that named them), `debug_entry` and `attach_entry` (the
entry names to pick in the IDE), `dry_run`, and `files`, one `{ path, ide, action, reason }` per file in the order of
the table, where `action` is `created`, `merged`, `replaced`, `unchanged` or `skipped` and `reason` says why a file
was skipped (else `null`).

Error codes (in `data.reason`): `no_project`, `ide_files_no_game`, `ide_files_unknown_ide` (an `ides` entry outside
the three) and `ide_files_write_failed` (a file could not be written; the files before it were).

```json
{"jsonrpc":"2.0","id":1,"method":"editor.ide_files","params":{"ides":["vscode","zed"],"dry_run":true}}
```

The Tools menu item writes all three families without `overwrite` and shows how many files were written, unchanged
and skipped; call the method with `dry_run` to see each file's reason.
