# Writing editor UI tests with egui_kittest

`egui_kittest` (the egui-0.36 release, a dev-dependency of `regia_editor`, ADR-14639) runs an egui
panel in a test `Harness` and finds its widgets through the AccessKit tree, the same tree a screen
reader reads. A test names a widget by its spoken label, clicks or types into it, steps the frame
and checks what the panel did. It needs no window, no GPU and no wall-clock waits.

The worked example is `crates/regia_editor/tests/kittest_play_toolbar.rs`, which drives the play
toolbar (`regia_editor::shell::play_buttons`). Copy its shape for a new panel.

## The pattern

```text
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};   // the query methods; NodeT for the AccessKit node

struct Toolbar { mode: Option<PlayMode>, pressed: Option<PieRequest> }

let mut harness = Harness::builder()
    .with_pixels_per_point(2.0)              // 200 % interface scale; 1.0 for 100 %
    .build_ui_state(
        |ui, state: &mut Toolbar| {
            if let Some(r) = regia_editor::shell::play_buttons(ui, state.mode) {
                state.pressed = Some(r);
            }
        },
        Toolbar { mode: Some(PlayMode::Paused), pressed: None },
    );

harness.get_by_label("▶ Resume").click();  // panics if no node, or more than one, has the label
harness.run();                              // steps frames until the UI settles
assert_eq!(harness.state().pressed, Some(PieRequest::Resume));
```

- **State.** Keep whatever the panel reads or returns in the harness state (`build_ui_state`) and
  assert on `harness.state()`. To play the editor loop's part (apply a request, change the
  selection), write through `harness.state_mut()` and call `harness.run()` again.
- **Finding widgets.** `get_by_label` wants exactly one match; `query_by_label` returns an
  `Option` for "is it drawn?" checks; `get_all_by_label` lists repeats. `get_by_role`,
  `get_by_role_and_label` and `get_by_label_contains` exist too. The label is the AccessKit name, so a glyph-only button needs a
  spoken name first (`regia_editor::a11y_audit::glyph_button`, [Editor accessibility
  (agents)](editor-a11y.md)); a test that cannot find a widget by name has found an
  accessibility bug.
- **Input.** `node.click()`, `node.type_text("…")`, `node.focus()`, and `harness.key_press(egui::Key::Tab)`
  for keyboard routes. Each queues input for the next frame: call `harness.run()` (or `step()`)
  before asserting.
- **Disabled widgets.** `node.accesskit_node().is_disabled()` reads the AccessKit flag (`NodeT` in
  scope); a click on a disabled button produces no `clicked()`.
- **Scale.** Run each behavior at 100 % and 200 % (`with_pixels_per_point`). The plan's
  accessibility bar includes the doubled scale; the example wraps the body in a function and calls
  it from one `#[test]` per scale.
- **Names in the AccessKit tree.** For a whole-panel audit (every operable widget has a name), keep
  using `a11y_audit::unnamed_widgets` on the frame's `accesskit_update` as the accessibility page
  shows; kittest is for driving the panel.

## Rules

- `egui_kittest` stays a dev-dependency. Do not enable its `wgpu` or `snapshot` features: they
  render image snapshots, and image goldens are blessed only on the reference host by the lead
  (`docs/06-testing-and-ci.md`). Assert on state and the AccessKit tree instead.
- Prefer a `#[cfg(test)] mod tests` beside the panel (it builds into the existing library test
  binary) when the panel's draw function is private; use a file under `crates/regia_editor/tests/`
  only for public panels, since every file there is one more linked test binary.
- Labels that go through `tr!` resolve to their English text unless the test switches the editor's
  language, so tests query the English label.
- No sleeps: `harness.run()` steps frames until egui stops asking for a repaint.

## Tests

```sh
cargo test -p regia_editor --test kittest_play_toolbar   # click by label at 100 % and 200 %; disabled Stop; Resume → Pause
```
