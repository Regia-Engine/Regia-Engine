# Keyboard layout presets

`input.keyboard_layout` reads a preset's 30 letter-block labels, the labels of the other
printable keys, physical codes and positional movement source. It requires `read` permission and works without an
`InputPlugin` or window. It does not change the host's bindings.

```json
{"method":"input.keyboard_layout","params":{"layout":"colemak"}}
```

The result has `layout` (canonical lowercase name), `layouts` (`qwerty`, `colemak`,
`azerty`, `colemak_dh`, `azerty_be`, `azerty_afnor`), `keys` (30 `{label, physical_key}`
rows in physical row order), `extended_keys` (the number row, the punctuation keys and the
ISO key right of the left Shift, same row shape, in key order; 17 or 18 rows), and
`movement` (`{"Keys2D":{"up":"KeyW","down":"KeyS","left":"KeyA","right":"KeyD"}}`).
Names and ASCII letter labels ignore case; physical codes are case-sensitive.

| Preset | Up / down / left / right labels | Example label → physical code |
|---|---|---|
| `qwerty` | W / S / A / D | E → `KeyE` |
| `colemak` | W / R / A / S | F → `KeyE`, N → `KeyJ`, ; → `KeyP` |
| `azerty` | Z / S / Q / D | Z → `KeyW`, Q → `KeyA`, M → `Semicolon` |
| `colemak_dh` | W / R / A / S | B → `KeyT`, M → `KeyH`, X → `KeyZ`, Z → `KeyB` |
| `azerty_be` | Z / S / Q / D | = → `Slash`; extended: - → `Equal`, µ → `Backslash` |
| `azerty_afnor` | Z / S / Q / D | . → `KeyM`, ; → `Slash`; extended: @ → `Backquote`, / → `Quote` |

`colemak` is the original layout; `colemak_dh` is the current Colemak-DH (M on the home row)
with the angle-mod bottom row of xkeyboard-config's `us(colemak_dh)`: X C D V start on the key
right of the ISO key and Z sits on both the ISO key and the B position, so ANSI boards have it
too. `azerty` is classic French, `azerty_be` Belgian and `azerty_afnor` the revised French
standard (AFNOR NF Z71-300). Labels are the unshifted characters (a dead key shows its accent,
`^`), except the number row's Digit keys, which carry their digit on every preset; US QWERTY has
no character on the ISO key, so its `extended_keys` has 17 rows. Modifiers, Backspace, CapsLock,
function keys, shifted characters and AltGr remain explicit physical bindings. In particular, it does not implement the
optional Colemak CapsLock-to-Backspace OS remap. Text entry still uses the platform's
logical key and text-input events.

Errors: `keyboard_layout_bad_params` for a missing, non-string or unknown layout,
or extra parameters. The dispatcher can also reject an overlong layout name
(limit: 32 bytes) with the universal `F0002` error. No fallback silently selects
another layout.

## Construct and verify a binding

Hosts use `regia_input::KeyboardLayout::{Qwerty,Colemak,Azerty,ColemakDh,AzertyBelgian,AzertyAfnor}`.
`physical_key` returns an `Option<KeyCode>` for a letter-block label; `key_label` returns the
preset label for a letter-block physical key. `extended_physical_key` and `extended_key_label`
do the same for every printable key (the letter block first, so a label printed on two keys
resolves to the letter block's, else the first in key order). `keys` and `extended_keys`
enumerate the pairs, `movement_keys` constructs an
`InputSource::Keys2D`, and `ALL`, `name`, `parse` support a host's layout selector.

```rust,wrap
use regia_input::{ActionKind, Binding, InputConfig, KeyCode, KeyboardLayout};

let layout = KeyboardLayout::Colemak;
let input = InputConfig::new()
    .action("Move", ActionKind::Axis2D)
    .binding(Binding::new("Move", layout.movement_keys()));
assert_eq!(layout.physical_key("F"), Some(KeyCode::new("KeyE")));
```

For an existing host, read the preset, then use physical codes in the established
[rebinding workflow](input-rebind.md): start `input.rebind` for the intended action
and feed `play.inject_input` physical key events. `input.rebind_state` verifies the
stored physical binding. For example, Colemak F uses
`{"type":"key","key":"KeyE","text":"f","state":"pressed"}`; send its release
as `key: "KeyE"` too. `play.wait_until` and `play.expect` can then verify the action's
host-visible effect as described in [Testing](testing.md). Existing custom
bindings and saved profiles are never rewritten merely by querying a layout.

Automated checks: `regia_input --test keyboard_layout_presets` pins the mappings (the
Colemak-DH, Belgian and AFNOR rows and the extended keys too, ADR-10238),
round trips, invalid labels and physical press/release behavior with changing
logical labels; `regia_agent --lib keyboard_layout` exercises the real dispatcher
and malformed requests. No screenshots or golden images are needed for this query.
