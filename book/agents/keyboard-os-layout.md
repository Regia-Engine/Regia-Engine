# Keyboard OS layout

The `Keyboard` resource answers layout questions for button prompts and the rebinding UI from
the layout the player actually uses (ADR-14602): which physical keys type a logical key, what
to print for a physical key, and a generation counter that moves whenever those answers change.
Bindings stay physical (`KeyQ`); only labels and reverse lookups follow the layout.

```json
{"method":"input.keyboard_keymap","params":{"logical":"a","physical":"KeyQ"}}
```

On a French AZERTY desktop the answer is:

```json
{"generation":1,"name":"French","source":"os","preset":"qwerty",
 "entries":[{"physical_key":"KeyQ","logical_key":"a","label":"a"}, "…"],
 "physical_keys":["KeyQ"],"label":"a"}
```

`input.keyboard_keymap` requires `read` permission and an `InputPlugin`. Both parameters are
optional: `logical` adds `physical_keys` (every key that types it, in key order; empty when none
does), `physical` adds `label` (`null` when the layout says nothing about the key, such as `F1`).
`entries` lists the whole table: `logical_key` in `KeyboardInput::logical_key` spelling
(`"Dead(Some('^'))"` for a dead key) and `label`, the text to print (`"^"`).

Errors: `F0013` when the app has no input layer (no `Keyboard` resource);
`keyboard_keymap_bad_params` when `logical` or `physical` is not a string or the parameters
carry extra fields. The dispatcher rejects a `logical` or `physical` longer than 64 bytes with
the universal `F0002` error.

## Where the answers come from

`source` says which of three answers is in use:

| `source` | When | `name` |
|---|---|---|
| `os` | The OS keymap was read: on the first frame and whenever a window gains focus | The OS name (`"French"`, `"German (Switzerland)"`) or `null` |
| `learned` | No OS keymap could be read and a key press disagreed with the preset | `null` |
| `preset` | Neither: the `KeyboardLayout` preset (QWERTY unless the game set another) | The preset name (`"qwerty"`) |

Each OS is read behind the platform seam:

| OS | Query | Name |
|---|---|---|
| Linux (X11 and Wayland) | libxkbcommon compiles the X server's `_XKB_RULES_NAMES` (active group), else `XKB_DEFAULT_LAYOUT` and friends, else `/etc/X11/xorg.conf.d/00-keyboard.conf` | xkb layout name |
| Windows | `ToUnicodeEx` on the thread's keyboard layout | The registry's layout text |
| macOS | `UCKeyTranslate` on the current keyboard layout input source (main thread) | The input source's localized name |
| Android | `KeyCharacterMap` of the first physical alphabetic keyboard, else the virtual one | `InputDevice.getKeyboardLayoutType()` (API 34+) |
| iOS, web | No query; preset and learned keys only | |

A key press also corrects the table: an unmodified, non-repeating press whose text disagrees
with the current answer for its key replaces it (so a layout switched while the window kept
focus is picked up on the next key typed). Presses under Shift, Control, Alt, AltGr or
Super/Meta teach nothing, upper case is stored as lower case (Caps Lock), and a digit typed on a
number-row key that currently answers a symbol is ignored (Caps Lock on AZERTY shifts the number
row). Synthetic presses whose logical key copies the physical name (`play.inject_input` without
`text`) teach nothing.

## Game code

```rust
# use regia_app::prelude::*;
use regia_input::{KeyCode, Keyboard, KeyboardLayoutChanged};

fn prompt(keyboard: Res<Keyboard>, mut changed: MessageReader<KeyboardLayoutChanged>) {
    if changed.read().last().is_some() {
        let jump = keyboard.label_of(&KeyCode::new("Space"));
        let forward = keyboard.label_of(&KeyCode::new("KeyW")); // "z" on AZERTY
        let _ = (jump, forward);
    }
}
```

- `Keyboard::physical_keys(logical) -> Vec<KeyCode>` returns every alias: a Caps Lock the OS
  remapped to Backspace makes `physical_keys("Backspace")` return both keys.
- `Keyboard::label_of(&KeyCode) -> Option<String>` returns the unmodified text (lower case for
  letters), a dead key's accent, or a named key (`"Backspace"`); fall back to the code name
  when it is `None`. A dead key reported as a combining mark (`Dead(Some('\u{302}'))`, as
  Android key events spell it) labels and matches as its spacing accent (`"^"`); a dead key
  with no accent (`Dead(None)`) teaches nothing.
- `Keyboard::layout_generation()` grows on every change, and a `KeyboardLayoutChanged
  { generation, name, source }` message is sent in `PreUpdate` on the same frame.
- `Keyboard::layout_name()`, `layout_source()`, `keymap()`, `logical_key(&KeyCode)` and
  `preset()` read the rest; `set_keymap(OsKeymap)`, `clear_keymap()` and
  `set_preset(KeyboardLayout)` replace the answers (a test or a game with its own layout
  setting). `set_keymap` with an identical keymap does not move the generation.
- `KeyboardLayout::physical_keys(logical)` is the preset-only lookup (every preset alias:
  Colemak-DH's `z` is on `KeyB` and `IntlBackslash`).
- `regia_platform::read_os_keymap()` and `regia_platform::keyboard_layout_name()` query the OS
  directly; on Linux, `regia_platform::keymap::keymap_from_xkb_text` builds the table from an
  xkb keymap text (tests, custom layouts).
- `InputPlugin::without_os_keymap()` skips the OS read, for tests and tools that need the same
  answers on every machine.

## Limits

- Wayland without an X server (no Xwayland) and no configured layout answers from the preset
  and learned keys: the compositor's keymap is not read yet.
- A layout switched while the window stays focused is picked up key by key, as each key is
  typed, until the next focus gain re-reads the whole table.
- iOS and the web have no keymap query.

Automated checks: `regia_input --test keyboard_os_layout` pins the AZERTY lookups, the
generation and learning; `regia_platform --test keymap_xkb` compiles an AZERTY xkb keymap
through libxkbcommon (skipped with a message when the library is missing);
`regia_platform --test keymap_live` reads the machine's own keymap and checks that it is well
formed (it passes on `None`, for example off the macOS main thread or with no display);
`regia_agent --lib keyboard_layout` drives `input.keyboard_keymap` through the dispatcher.
See also [Keyboard layout presets](keyboard-layout-presets.md).
