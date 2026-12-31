# Regia patches to winit 0.30.13 (Apache-2.0, upstream rust-windowing/winit)

Portions ported from winit (https://github.com/rust-windowing/winit), version 0.30.13, commit
`e9809ef54b18499bb4f2cac945719ecc2a61061b`. Copyright (c) the winit contributors and
Pierre Krieger. Apache-2.0. The licence text is `LICENSE`. The root `Cargo.toml` points
`[patch.crates-io] winit` here, so every workspace crate and `egui-winit` build this copy.

The tree is the published 0.30.13 crate, rewritten as a standalone package (`edition`,
`license`, `rust-version` and `repository` inlined, `dpi = "0.1.1"` from crates.io, no
`[workspace]`, the `dpi/` member not shipped), plus the patches below. `rustfmt.toml`
sets `disable_all_formatting` so `cargo fmt --all` leaves the vendored sources as they
are. Removed from the git checkout: `.git`, the `dpi/` workspace member, and the fork's
`PATCHES.md`. Not imported: `docs/egui-037-migration-plan.md`.

Fork each patch was taken from: https://github.com/storytold/winit, branch `craft/0.30.13`,
tip `60d49bec0ab21a0f085dd0f89587771d42fdeda4`. The commit named on each row is that
fork's commit. Upstream status is against rust-windowing/winit. None of these fixes are
in the 0.30.13 tag.

## Carried

| Id | Fork commit | What | Upstream |
|---|---|---|---|
| W1 | `b357a3328792acc8e409d421c07c37ac0192fd08` | Windows 11 applies the `WM_DPICHANGED` rectangle the system suggests, so a cross-monitor drag is not nudged back onto the old monitor. | Backport of rust-windowing/winit#4341, merged on master after 0.30.13. Applied cleanly. |
| W2 | `13ca693b1e615e04c526c19156eb2091a9f5f21a` | Wayland destroys a seat's text input when the seat is removed, not when the seat loses some other capability. | Not in 0.30.13 (rust-windowing/winit#4747). Applied cleanly. |
| W11 | `4df8554b7d1c50c78d092a6c1ef0fa1d533ab80f` | X11 scale factor uses the server's configured DPI before the output's physical DPI. | Not in 0.30.13. Applied cleanly. |
| W14 | `c488d2e9a7ba71daeb5930af8595a73aac507cf9` | macOS application termination that the app opted into becomes a close request the app can cancel. | Not in 0.30.13. Applied cleanly. |
| W15 | `cf73a29ce8ae6adfc7a28053f2e7de40cc3e4b3a` | Wayland reports hovered and dropped files through winit's data device. | Not in 0.30.13. Applied cleanly. |
| W15 | `b05ce129330849c97afd65509668e7aea103b923` | Wayland clipboard text is offered through winit's data device. | Not in 0.30.13. Applied cleanly. |
| W15P/W15I | `ae48c756a3b81125eb796c0cc6dccf60990d1181` | Bounded Wayland clipboard: regular and PRIMARY selections, PNG with `MAX_TRANSFER_BYTES` (16 MiB) and an image-budget admission bound, and the IME lifecycle repairs that ride with that integration. | Not in 0.30.13. The migration-plan document and the fork patch list were not imported. A scroll-phase file that is not part of 0.30.13 was not imported. |
| W18 | `894bf2d7338ce3f5663632f9cd083a4f1355c8e2` | Windows keeps a hidden system caret at the IME cursor area. | Not in 0.30.13. |
| W19 | `fa2e1b3d76733821b17cc0f7e5931406a8a7cbb7` | Windows does not send keys the IME takes as key presses. | Not in 0.30.13. Applied cleanly. |
| W20 | `019c95f115b59b406d59f2687d6c202d5bf53b3a` | X11 keeps one input context per window when IME is disallowed and allowed again. | Not in 0.30.13. Resolved onto 0.30.13 without an earlier context-recreation patch. |
| W21 | `23bb19a7a9d196d0073554b8aa8d362e845b77b7` | X11 sends the IME spot once the input method is quiet. | Not in 0.30.13. Applied cleanly. |
| W22 | `0816871e624411b3216fc309a905da2ae37b4a91` | macOS: replacement ranges, text typed without a composition, and teardown that does not panic when the window is already gone. | Not in 0.30.13. Ported onto the 0.30.13 view. The fork's earlier macOS commit-flow, startup-retry and window-drag patches were not carried, so `insertText` still commits while marked text is present, and the document is updated only in the arms that deliver text. |
| W22 | `063cfe9e542302bb31c2e48be1b0ccee31cf2dd2` | `insertText` does not change the IME document when the text is dropped. | Follow-up of W22. Resolved the same way. |
| W23 | `c8cd8aa1497789978f77548794b0b7819ed15d72` | macOS names a key pressed with Command from the layout's Command table. | Not in 0.30.13. Applied cleanly. |
| W24 | `4b5bc5a03a3f9ce2f11503a02713f6030b882820` | `Window::reset_ime` on X11, Wayland, Windows and macOS. Android, web and orbital get an empty method so the shared API compiles; iOS got one too, which RE2 below replaces. | Not in 0.30.13. Applied cleanly. |
| W24 | `953f5e9b97f3a134d63b512f1cfbfcc27995590b` | Windows `reset_ime` drops the preedit without committing it. | Follow-up. Applied cleanly. |
| W24 | `e63d567116973abfb253e4403097569c0d3db58a` | Wayland `reset_ime` docs: an input method may commit on focus-out. | Follow-up. Applied cleanly. |
| W25 | `eb4007da9efdc4aeac157a92b06865ab3021b526` | X11 and Wayland report the Latin-layout key of a key on a non-Latin layout. | Not in 0.30.13. Applied cleanly. |
| W26 | `2b9cd1cf471c06b43fed03b10ab397b9344f766f` | macOS deletes replaced text by byte count with the commit (`WindowExtMacOS::take_ime_delete_surrounding`). | Not in 0.30.13. Resolved onto the W22 port. |
| W27 | `f40c76a238da0ea79a38b4183451652c0ea0ea53` | Wayland IME surrounding text and delete-surrounding. | Not in 0.30.13. Applied cleanly. |
| W27 | `e592e35d80ef7c0df3c025fd784e1d006e7bbebd` | Wayland `set_ime_surrounding_text` sends nothing when the text is unchanged. | Follow-up. Applied cleanly. |
| W43 | `33b1788943c9a8be30854193e4f51024b5aa2aaf` | A Wayland frame callback that never arrives no longer freezes redraws of a window that is in use. | Not in 0.30.13. Resolved onto the clipboard integration's event delivery. |
| W43 | `218aed71f082e18428e36d54981cec32964901e3` | Hiding, occlusion and a suspended window are not a sign the window is in use. | Follow-up. |
| W51 | `b975db85718ef24b00e59bf6b1493f608fa55e5a` | macOS delivers events queued during an event in every common run-loop mode, including a live resize. | Not in 0.30.13. The deferred-dispatch counter from an uncarried input-order commit is not included; the common-mode queue and the requeue-while-busy path are. |
| W52 | `ea852334431c1850762c7ea2bfcf52c288d03268` | Windows sends a synthetic release for keys held when a menu loop starts, and drops a press still waiting for its character. | Not in 0.30.13. The unrelated Alt-code tests that shared the parent were not imported. |
| W53 | `e3973442aa6980780a80a4819114c6fa4fb731dd` | macOS does not drop a fullscreen change asked for before the current transition starts. | Not in 0.30.13. Applied cleanly. |
| W53 | `4eb1c70c14f5a962a91883a7becfd84a269f0d08` | macOS undoes a fullscreen change whose transition never started, and applies a change asked for in the meantime. | Not in 0.30.13. |
| W54 | `590cca1b6a7fd6c0a5d56336f3db6074e1902e53` | Closing a macOS window in exclusive fullscreen releases the display. | Not in 0.30.13. Applied cleanly. |
| W55 | `9707361beb38b0de10443ab031013f7b20173b15` | A maximize asked for while macOS fullscreen is entered is applied when the window is windowed again. | Not in 0.30.13. |
| W56 | `9a8d63bbaf0b676a5b1909a97938897015acccef` | X11 `with_skip_taskbar` writes `_NET_WM_STATE_SKIP_TASKBAR` before every map and asks the window manager for it again after a later map. | Not in 0.30.13. Applied cleanly. ADR-16811. |
| R1 | none, a Regia patch | X11 `with_transient_for` writes `WM_TRANSIENT_FOR` before the first map. | Not in 0.30.13, which has only `with_embed_parent_window`. ADR-16811. |

## Written for this copy

These are not from the fork. They were written here against Apple's UIKit documentation.

| Id | Files under `src/platform_impl/ios/` | What | Upstream |
|---|---|---|---|
| RE1 | `scene.rs`, `scene_state.rs`, `app_state.rs`, `event_loop.rs`, `window.rs`, `view_controller.rs` | UIKit scene life cycle: `RegiaWindowSceneDelegate` (a `UIWindowSceneDelegate` the app's `UIApplicationSceneManifest` names) attaches the windows to the scene and turns scene activation, backgrounding and disconnection into the same `Resumed` / `Suspended` events the application delegate gives. An app without the manifest keeps the application life cycle. | Not in 0.30.13. |
| RE2 | `text_input.rs`, `marked_text.rs`, `view.rs`, `window.rs` | Marked text: the keyboard's first responder is a view that implements `UITextInput`, so input methods that compose send `Ime::Preedit` and `Ime::Commit`; uncomposed text stays `KeyboardInput`. `set_ime_cursor_area` places the candidate list, and `Window::reset_ime` drops the composition without committing it. | Not in 0.30.13. |

RE1 and RE2 add objc2-ui-kit and objc2-foundation features to `Cargo.toml` for the iOS targets.
## Regia's own

| Id | What | Upstream |
|---|---|---|
| R1 | Wayland: `MonitorHandleExtWayland::logical_size` (the `xdg_output` size winit already receives) and `ActiveEventLoopExtWayland::has_fractional_scaling`. Read only. `regia_platform` computes the size of a fullscreen window from them before the switch (ADR-20134). | Not in 0.30.13. |

`Cargo.toml` also enables rustix features `event`, `fs` and `pipe` on the Unix target. The bounded clipboard reads pipes through those features.

## Not carried

- The KDE blur feature gate (`wayland-kde-blur`, fork commit `0ecdbe5e`) is not imported. Its protocol XML is LGPL-2.1. No protocol XML was copied. The published crate's optional `wayland-protocols-plasma` dependency and the existing Apache-2.0 Rust calls stay as they are in 0.30.13. `Window::set_blur` on Wayland behaves as it does in the published crate.
- Ordered IME-reset dispatch (fork commit `a517b384`) is not imported. It edits the Android backend. The only Android change in this tree is the empty `Window::reset_ime` from W24.
- macOS commit-flow, first-key retry, emoji-picker-only path and window-background dragging that the fork stacked under W22 were not imported. W22's document, replacement ranges, plain insert and teardown were ported onto 0.30.13 instead.
- Windows cursor-from-`GCS_CURSORPOS`, hidden-maximized windows, and the other fork commits outside the table above were not imported.

## Workarounds this copy does not replace

- Editor quit on Wayland still drops the surface, the window and then the egui-winit state while the display connection is open (ADR-1655). egui-winit 0.36 still uses its own clipboard client. W15 does not remove that client.
- Unfocused windows and focused vsync-off still skip `pre_present_notify` (ADR-1750, ADR-8170). macOS and iOS still never call it (ADR-8784). W43 stops a lost frame callback from freezing redraws. It does not make those skips dead.
- The engine's own Wayland file-drop listener stays (ADR-14937). W15 also reports drops through winit. Both paths remain until a compositor run shows one is redundant.

Entry in `docs/decisions.md`: ADR-15354.
