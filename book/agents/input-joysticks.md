# Joysticks, throttles and wheels: raw axes and buttons (agents)

ADR-16514. A flight stick, a throttle quadrant, a HOTAS or a wheel is a gamepad-class device, but most of its
elements have no place in the standard gamepad layout (`LeftStickX`, `South`, `RightTrigger`, ...). Regia reports
those elements by their native code instead of dropping them: an unnamed axis arrives as `GamepadAxis::Raw(code)`
and an unnamed button as `GamepadButton::Raw(code)`. They are ordinary gamepad sources: they show up in `Pad`,
bind like any other gamepad element, rebind by capture, and can be injected in a playtest.

## Native codes

The code is the backend's native element code as an unsigned 32-bit number. It is stable for one device on one
platform and differs between platforms, so a game that ships default bindings for a stick keys them by platform,
or lets the player capture them.

| Platform | Code |
|---|---|
| Linux (evdev) | `(event type << 16) \| event code`: absolute axes are type 3, keys type 1. `ABS_THROTTLE` (6) is `0x30006`; `BTN_TRIGGER` (`0x120`) is `0x10120`. |
| Windows (Windows.Gaming.Input raw controller) | `(element kind << 16) \| index` |
| Windows (XInput) | the XInput element index |
| macOS (IOKit HID) | `(usage page << 16) \| usage`: the generic desktop page is 1, so `Z` (`0x32`) is `0x10032`; the button page is 9. |
| Web, Android, iOS | not reported yet: these backends deliver only the standard layout. |

Axis values keep the backend's range (usually -1 to 1 for a stick axis, 0 to 1 or -1 to 1 for a throttle, depending
on the device). Regia applies no dead zone, curve or calibration to a raw element; the game or the binding's
modifiers do that. A raw button reports its analog value and counts as pressed at `BUTTON_THRESHOLD`.

## Game-side API

- `Pad::raw_axes()` and `Pad::raw_buttons()` iterate the raw elements of one pad by code. `Pad::axes` and
  `Pad::buttons` hold them too, under `GamepadAxis::Raw(code)` and `GamepadButton::Raw(code)`.
- The `Pad::info` field holds a `PadInfo`: `mapping` (`PadMapping`: `Database` when the SDL-format mapping database named
  the elements, `Driver` when the OS driver did, `Unmapped` when nothing did, `Unreported` when the backend did not
  describe the device), `os_name`, `vendor_id`, `product_id`, and `axis_codes` / `button_codes` (the native code of
  each standard-layout element the mapping named).
- `Gamepads::set_raw_for_mapped(true)` also reports every named element a second time as its `Raw` twin with the
  backend's unnormalized value, so a game can bind a mapped device by native code too. Off by default.
- A binding: `InputSource::gamepad_axis(GamepadAxis::Raw(0x30006))` or
  `InputSource::gamepad_button(GamepadButton::Raw(0x10120))`. In an input config RON file the same sources are
  `GamepadAxis(Raw(196614))` and `GamepadButton(Raw(65824))` (RON writes the number in decimal).
- Rebind capture (`input.rebind`) records a raw element like any other gamepad input. Its label is
  `Axis 0x30006` / `Button 0x10120`.

## Method

- `input.joysticks { raw_for_mapped? }`. With no parameters it reports. `raw_for_mapped` (boolean) switches the
  twin reporting described above; it needs a world with gamepad input (`input_joysticks_no_input` otherwise). Not
  persisted. Mutating; permission `edit_scene`.
  Returns `{ devices, raw_for_mapped, live }`. Each device is `{ device, name, mapping, os_name, vendor_id,
  product_id, axis_codes, button_codes, raw_axes, raw_buttons }`. `mapping` is `database`, `driver`, `unmapped` or
  `unreported`. `axis_codes` entries are `{ axis, code, hex }` and `button_codes` entries `{ button, code, hex }`.
  `raw_axes` entries are `{ code, hex, value }` and `raw_buttons` entries `{ code, hex, value, pressed }`. `hex` is
  the same code as a `0x` string. A raw element appears once the device has reported it. `live` is false when the
  world has no `Gamepads` resource.

```json
{"method": "input.joysticks", "params": {}}
{"method": "input.joysticks", "params": {"raw_for_mapped": true}}
```

A stick with an unmapped throttle and base button, after moving both:

```json
input.joysticks {}
→ {
  "devices": [
    {
      "device": 7,
      "name": "Test Stick",
      "mapping": "unmapped",
      "os_name": "Test Stick",
      "vendor_id": 4660,
      "product_id": 22136,
      "axis_codes": [{"axis": "LeftStickX", "code": 196608, "hex": "0x30000"}],
      "button_codes": [],
      "raw_axes": [{"code": 196614, "hex": "0x30006", "value": -0.5}],
      "raw_buttons": [{"code": 65824, "hex": "0x10120", "value": 1.0, "pressed": true}]
    }
  ],
  "raw_for_mapped": false,
  "live": true
}
```

## Injecting raw elements

`play.inject_input` `gamepad_axis` and `gamepad_button` events name a raw element `raw:<code>`, the code in hex
(`raw:0x30006`) or decimal (`raw:196614`):

```json
{"method": "play.inject_input", "params": {"events": [{"type": "gamepad_axis", "axis": "raw:0x30006", "value": -0.5}, {"type": "gamepad_button", "button": "raw:0x10120"}]}}
```

## Errors

| `data.code` | When | Fix |
|---|---|---|
| `input_joysticks_bad_params` | The parameters are not `{ raw_for_mapped? }`, or `raw_for_mapped` is not a boolean. | Pass `{ "raw_for_mapped": true }` or nothing to read. |
| `input_joysticks_no_input` | `raw_for_mapped` was given but the world has no `Gamepads` resource. | Call it in a running game with `InputPlugin`, or omit `raw_for_mapped`. |
