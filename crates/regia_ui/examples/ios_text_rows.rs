// SPDX-License-Identifier: MPL-2.0
//! Composed text on iOS, from UIKit to a runtime-UI text field (spec 140 § 6.2).
//!
//! A windowed app with one focused [`TextInput`]. It finds the view that has the keyboard and sends
//! it the `UITextInput` messages an input method sends (`setMarkedText:selectedRange:`,
//! `insertText:`, `deleteBackward`, `unmarkText`), then checks the field and the `ImeEvent`s after
//! each one. The last line on stderr is `ios text rows: {"passed":…,"failed":…,"rows":[…]}`.
//! `cargo xtask ios-sim-pass` packages and runs it in the Simulator.
//!
//! With `REGIA_TEXT_LOG=<file>` in the environment it sends nothing itself: it keeps the field focused
//! for a real keyboard, and appends `{"text":…,"preedit":…}` to the file at every change.

#[cfg(not(target_os = "ios"))]
fn main() {
    eprintln!("ios_text_rows: runs on iOS only (cargo xtask ios-sim-pass on a Mac)");
}

#[cfg(target_os = "ios")]
fn main() {
    ios::run();
}

#[cfg(target_os = "ios")]
mod ios {
    use regia_app::prelude::*;
    use regia_ecs::ecs::message::MessageCursor;
    use regia_platform::{ImeEvent, PlatformPlugin, PrimaryWindow, Window};
    use regia_ui::focus::FocusState;
    use regia_ui::prelude::*;
    use regia_ui::text_input::TextInput;
    use serde_json::{Value, json};

    /// Frames given to the keyboard session to start before the run fails.
    const START_FRAMES: u32 = 1200;
    /// Frames between a UIKit call and its check: the event reaches the field on the next update.
    const SETTLE_FRAMES: u32 = 3;

    /// The few Objective-C calls the rows need, on the main thread.
    #[allow(unsafe_code)]
    mod uikit {
        use std::ffi::{CStr, c_char, c_void};

        pub type Id = *mut c_void;

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct Range {
            pub location: usize,
            pub length: usize,
        }

        // SAFETY: the declarations match `<objc/runtime.h>` and `<objc/message.h>`.
        // `objc_msgSend` is always cast to the called method's own signature below.
        #[link(name = "objc", kind = "dylib")]
        unsafe extern "C" {
            fn objc_getClass(name: *const c_char) -> Id;
            fn sel_registerName(name: *const c_char) -> Id;
            fn objc_msgSend();
        }

        fn class(name: &CStr) -> Id {
            // SAFETY: `name` is a C string; an unknown class is null, and messages to null do nothing.
            unsafe { objc_getClass(name.as_ptr()) }
        }

        fn sel(name: &CStr) -> Id {
            // SAFETY: `name` is a C string.
            unsafe { sel_registerName(name.as_ptr()) }
        }

        macro_rules! send {
            ($to:expr, $sel:expr $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
                // SAFETY: every use names a method whose arguments and result have these types, and
                // runs on the main thread.
                unsafe {
                    let f: unsafe extern "C" fn(Id, Id $(, $ty)*) -> $ret =
                        std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
                    f($to, sel($sel) $(, $arg)*)
                }
            }};
        }

        fn string(text: &str) -> Id {
            let text = std::ffi::CString::new(text).unwrap_or_default();
            send!(class(c"NSString"), c"stringWithUTF8String:", text.as_ptr() => *const c_char; Id)
        }

        fn find(view: Id, wanted: Id) -> Option<Id> {
            if send!(view, c"isKindOfClass:", wanted => Id; bool) {
                return Some(view);
            }
            let children = send!(view, c"subviews"; Id);
            let count = send!(children, c"count"; usize);
            (0..count).find_map(|i| find(send!(children, c"objectAtIndex:", i => usize; Id), wanted))
        }

        /// The window backend's text view, once it is the first responder.
        pub fn text_view() -> Option<Id> {
            let wanted = class(c"WinitTextInputView");
            let app = send!(class(c"UIApplication"), c"sharedApplication"; Id);
            let windows = send!(app, c"windows"; Id);
            let count = send!(windows, c"count"; usize);
            let view =
                (0..count).find_map(|i| find(send!(windows, c"objectAtIndex:", i => usize; Id), wanted))?;
            send!(view, c"isFirstResponder"; bool).then_some(view)
        }

        pub fn mark(view: Id, text: &str, location: usize, length: usize) {
            let range = Range { location, length };
            send!(view, c"setMarkedText:selectedRange:", string(text) => Id, range => Range; ());
        }

        pub fn insert(view: Id, text: &str) {
            send!(view, c"insertText:", string(text) => Id; ());
        }

        pub fn call(view: Id, name: &CStr) {
            send!(view, name; ());
        }

        pub fn has_marked_text(view: Id) -> bool {
            !send!(view, c"markedTextRange"; Id).is_null()
        }
    }

    /// One message to the view, and what the field and the events must be afterwards.
    struct Step {
        name: &'static str,
        act: fn(uikit::Id),
        text: &'static str,
        preedit: &'static str,
        /// The caret inside the composition, in bytes.
        cursor: Option<(usize, usize)>,
        ime: &'static [&'static str],
    }

    const STEPS: &[Step] = &[
        Step {
            name: "plain typing stays key input",
            act: |v| uikit::insert(v, "a"),
            text: "a",
            preedit: "",
            cursor: None,
            ime: &[],
        },
        Step {
            name: "marked text shows as a composition",
            act: |v| uikit::mark(v, "に", 1, 0),
            text: "a",
            preedit: "に",
            cursor: Some((3, 3)),
            ime: &["enabled", "preedit:に"],
        },
        Step {
            name: "a longer composition with the cursor inside it",
            act: |v| uikit::mark(v, "にほん", 1, 1),
            text: "a",
            preedit: "にほん",
            cursor: Some((3, 6)),
            ime: &["preedit:にほん"],
        },
        Step {
            name: "the chosen candidate replaces the composition",
            act: |v| uikit::insert(v, "日本"),
            text: "a日本",
            preedit: "",
            cursor: None,
            ime: &["preedit:", "commit:日本"],
        },
        Step {
            name: "backspace without a composition edits the field",
            act: |v| uikit::call(v, c"deleteBackward"),
            text: "a日",
            preedit: "",
            cursor: None,
            ime: &[],
        },
        Step {
            name: "a second composition",
            act: |v| uikit::mark(v, "ㅎㅏ", 2, 0),
            text: "a日",
            preedit: "ㅎㅏ",
            cursor: Some((6, 6)),
            ime: &["preedit:ㅎㅏ"],
        },
        Step {
            name: "backspace inside a composition edits only it",
            act: |v| uikit::call(v, c"deleteBackward"),
            text: "a日",
            preedit: "ㅎ",
            cursor: Some((3, 3)),
            ime: &["preedit:ㅎ"],
        },
        Step {
            name: "unmarkText accepts the composition as it stands",
            act: |v| uikit::call(v, c"unmarkText"),
            text: "a日ㅎ",
            preedit: "",
            cursor: None,
            ime: &["preedit:", "commit:ㅎ"],
        },
        Step {
            name: "a cancelled composition leaves the field",
            act: |v| {
                uikit::mark(v, "x", 1, 0);
                uikit::mark(v, "", 0, 0);
            },
            text: "a日ㅎ",
            preedit: "",
            cursor: None,
            ime: &["preedit:x", "preedit:"],
        },
    ];

    #[derive(Resource)]
    struct Rows {
        field: Entity,
        step: usize,
        wait: u32,
        frames: u32,
        ime: Vec<String>,
        results: Vec<Value>,
        failed: usize,
        done: bool,
    }

    /// The file of a run with a real keyboard, and the last line in it.
    #[derive(Resource)]
    struct KeyboardLog {
        file: std::fs::File,
        last: Value,
    }

    pub fn run() {
        let mut app = App::new();
        app.add_plugins(PlatformPlugin)
            .add_plugins(UiPlugin::code_only())
            .add_systems(Startup, spawn);
        match std::env::var_os("REGIA_TEXT_LOG") {
            None => {
                app.add_systems(Last, drive);
            }
            Some(path) => {
                let file = std::fs::File::create(&path);
                match file {
                    Ok(file) => app
                        .insert_resource(KeyboardLog {
                            file,
                            last: Value::Null,
                        })
                        .add_systems(Last, record),
                    Err(err) => {
                        eprintln!("ios text rows: cannot create {}: {err}", path.display());
                        return;
                    }
                };
            }
        }
        let _ = app.run();
    }

    /// Writes the field's state when a key changed it.
    fn record(
        rows: Res<Rows>,
        mut focus: ResMut<FocusState>,
        fields: Query<&TextInput>,
        mut log: ResMut<KeyboardLog>,
    ) {
        use std::io::Write;
        focus.focused = Some(rows.field);
        let Ok(input) = fields.get(rows.field) else {
            return;
        };
        let now = json!({ "text": input.text, "preedit": input.preedit });
        if now != log.last {
            if let Err(err) = writeln!(log.file, "{now}") {
                eprintln!("ios text rows: {err}");
            }
            log.last = now;
        }
    }

    fn spawn(world: &mut World) {
        let fill = Style {
            size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
            ..Default::default()
        };
        let line = Style {
            size: [Dimension::Points(240.0), Dimension::Points(44.0)],
            ..Default::default()
        };
        let root = world.spawn((UiRoot::default(), NodeStyle::new(fill))).id();
        let field = world
            .spawn((UiNode, NodeStyle::new(line), TextInput::default()))
            .id();
        world.entity_mut(root).add_child(field);
        world.insert_resource(Rows {
            field,
            step: 0,
            wait: 0,
            frames: 0,
            ime: Vec::new(),
            results: Vec::new(),
            failed: 0,
            done: false,
        });
    }

    fn check(rows: &mut Rows, name: &str, passed: bool, seen: &Value) {
        rows.failed += usize::from(!passed);
        rows.results
            .push(json!({ "check": name, "passed": passed, "seen": seen }));
    }

    fn finish(rows: &mut Rows) {
        rows.done = true;
        let passed = rows.results.len() - rows.failed;
        let line = json!({ "passed": passed, "failed": rows.failed, "rows": rows.results });
        eprintln!("ios text rows: {line}");
    }

    /// Sends one step to UIKit, waits for the event to pass through the app, and checks it.
    fn drive(world: &mut World, mut ime: Local<MessageCursor<ImeEvent>>) {
        let events: Vec<String> = ime
            .read(world.resource::<Messages<ImeEvent>>())
            .filter_map(|event| match event {
                ImeEvent::Enabled(_) => Some("enabled".into()),
                ImeEvent::Preedit(_, text) => Some(format!("preedit:{text}")),
                ImeEvent::PreeditCursor(..) => None,
                ImeEvent::Commit(_, text) => Some(format!("commit:{text}")),
                ImeEvent::Disabled(_) => Some("disabled".into()),
            })
            .collect();
        world.resource_scope(|world, mut rows: Mut<Rows>| {
            rows.ime.extend(events);
            if rows.done {
                return;
            }
            rows.frames += 1;
            if rows.step == STEPS.len() {
                unfocus(world, &mut rows);
                return;
            }
            let field = rows.field;
            world.resource_mut::<FocusState>().focused = Some(field);
            let Some(view) = uikit::text_view() else {
                if rows.frames > START_FRAMES {
                    let asked = world
                        .query_filtered::<&Window, With<PrimaryWindow>>()
                        .iter(world)
                        .any(|window| window.ime_enabled);
                    check(
                        &mut rows,
                        "the text view is the first responder",
                        false,
                        &json!({ "ime_enabled": asked }),
                    );
                    finish(&mut rows);
                }
                return;
            };
            let step = &STEPS[rows.step];
            if rows.wait == 0 {
                rows.ime.clear();
                (step.act)(view);
            }
            rows.wait += 1;
            if rows.wait <= SETTLE_FRAMES {
                return;
            }
            let Some(input) = world.get::<TextInput>(field) else {
                return;
            };
            let marked = uikit::has_marked_text(view);
            let passed = input.text == step.text
                && input.preedit == step.preedit
                && input.preedit_cursor == step.cursor
                && rows.ime == step.ime
                && marked != step.preedit.is_empty();
            let seen = json!({
                "text": input.text, "preedit": input.preedit, "cursor": input.preedit_cursor,
                "ime": rows.ime, "marked": marked,
            });
            check(&mut rows, step.name, passed, &seen);
            rows.step += 1;
            rows.wait = 0;
        });
    }

    /// Losing the focus in the middle of a composition ends the session without committing it.
    fn unfocus(world: &mut World, rows: &mut Rows) {
        let field = rows.field;
        if rows.wait == 0 {
            rows.ime.clear();
            if let Some(view) = uikit::text_view() {
                uikit::mark(view, "か", 1, 0);
            }
        }
        rows.wait += 1;
        if rows.wait == SETTLE_FRAMES {
            world.resource_mut::<FocusState>().focused = None;
        }
        if rows.wait <= 4 * SETTLE_FRAMES {
            return;
        }
        let text = world.get::<TextInput>(field).map(|input| input.text.clone());
        let passed = text.as_deref() == Some("a日ㅎ")
            && rows.ime == ["preedit:か", "preedit:", "disabled"]
            && uikit::text_view().is_none();
        let seen = json!({ "text": text, "ime": rows.ime });
        check(rows, "losing the focus drops the composition", passed, &seen);
        finish(rows);
    }
}
