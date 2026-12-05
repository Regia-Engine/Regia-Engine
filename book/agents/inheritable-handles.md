# Inheritable handles before spawn and exec

On Unix a descriptor without close-on-exec passes into every spawned child and into the new image
of a process that re-executes itself. gilrs-core 0.6 creates its hotplug `epoll` and `eventfd` and
opens gamepad devices without the flag, and cpal 0.18's ALSA host makes its wake pipe with
`pipe()`. A menu and game that `exec` each other gained one to three handles per round
(partner request R81, ADR-11031).

## What the engine does

- `PlatformPlugin` records the descriptors open when it is built (`process::record_startup_handles`):
  those came from the launcher (Steam's runtime keeps a lock this way) and stay inheritable.
- After `Startup`, and after each frame that announced a gamepad, it sets close-on-exec on every
  other descriptor above 2 that lacks it. The backend keeps its handle; only an `exec` closes it.
- `regia_platform::process::spawn(&mut command)` and `regia_platform::process::exec_self(command)`
  seal right before the spawn or `exec`, which covers a pad plugged in since the last frame.
- `process::keep_inheritable(fd)` passes a descriptor on deliberately.

Windows: handles are inherited only when created inheritable, and the input (Windows Gaming
Input) and audio (WASAPI) backends create none. `supported` is `false` there; `exec_self` returns
`Unsupported` (spawn the next image and exit instead).

```rust,wrap
// The menu becomes the game: no backend handle reaches the new image.
let mut next = std::process::Command::new(std::env::current_exe()?);
next.arg("--game");
let error = regia_platform::process::exec_self(next); // returns only on failure
```

## `platform.inheritable_handles`

`{}` → `{ supported, count, new_count, handles: [{ fd, target, at_startup, kept }], sealed_total }`.
Read permission. `target` is the link target on Linux and Android (`anon_inode:[eventfd]`,
`pipe:[123]`, `/dev/input/event3`), empty elsewhere. `new_count` counts the handles the next seal
would flag; after a frame that announced a pad it is 0. Error `inheritable_handles_unavailable`:
the descriptor list could not be read.

```json
{"jsonrpc":"2.0","id":1,"method":"platform.inheritable_handles","params":{}}
```

## Verify

`cargo test -p regia_platform --test inherit_handles`: handles opened the way gilrs and cpal open
theirs reach a plain `Command::spawn` child (the control), and reach neither a
`process::spawn` child nor the image after `process::exec_self`.
