// SPDX-License-Identifier: MIT OR Apache-2.0
// Portions ported from LoopCraft (https://github.com/storytold/loopcraft, commit
// 8c8ffb89349b6c123dc86206296f189a85479e91, `apps/loopcraft/src/system_settings.rs`: which desktop is asked for
// what, and the answer parsers), Copyright (c) 2026 ArtCraft Team and the LoopCraft contributors,
// MIT OR Apache-2.0, used under the MIT licence:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! The OS accessibility settings on Linux and the BSDs (ADR-16831).
//!
//! The desktop portal's settings interface is asked first, then the active desktop's own settings
//! tool. Everything runs on a thread, because a tool or the bus can take seconds to answer. A
//! `gdbus monitor` child prints a line for every portal setting that changes, which triggers a new
//! read; without it the settings are read again on a timer.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::Window;

use crate::os_accessibility::{Mailbox, OsAccessibilitySettings};

/// Time between reads while the portal monitor runs: only for settings the portal does not carry.
const SLOW: Duration = Duration::from_secs(30);
/// Time between reads without a monitor. Each read starts a few short processes.
const FAST: Duration = Duration::from_secs(10);
/// How long a burst of change lines may go on before the settings are read.
const SETTLE: Duration = Duration::from_millis(40);

/// What wakes the watcher thread.
enum Nudge {
    /// A portal setting changed.
    Changed,
    /// The monitor process ended.
    MonitorEnded,
    /// The watcher was dropped.
    Stop,
}

/// The watcher behind `crate::OsAccessibilityWatcher`.
pub(crate) struct AccessibilityWatch {
    mailbox: Arc<Mailbox>,
    nudge: Sender<Nudge>,
}

impl AccessibilityWatch {
    pub(crate) fn start(window: &Window, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let x11 = on_x11(window.display_handle().ok().map(|handle| handle.as_raw()));
        let mailbox = Arc::new(Mailbox::default());
        let (nudge, nudges) = channel();
        let (thread_mailbox, thread_nudge) = (Arc::clone(&mailbox), nudge.clone());
        let spawned = std::thread::Builder::new()
            .name("regia-os-a11y".into())
            .spawn(move || watch(x11, &thread_mailbox, &thread_nudge, &nudges, &*wake));
        if let Err(err) = spawned {
            tracing::warn!(target: "regia_platform", "OS accessibility settings are not followed: {err}");
        }
        Self { mailbox, nudge }
    }

    pub(crate) fn poll(&mut self) -> Option<OsAccessibilitySettings> {
        self.mailbox.take()
    }
}

impl Drop for AccessibilityWatch {
    /// Does not join: the thread may be waiting for a settings tool, and it owns nothing of the
    /// window.
    fn drop(&mut self) {
        let _ = self.nudge.send(Nudge::Stop);
    }
}

fn watch(
    x11: bool,
    mailbox: &Mailbox,
    nudge: &Sender<Nudge>,
    nudges: &Receiver<Nudge>,
    wake: &(dyn Fn() + Send + Sync),
) {
    let mut monitor = start_monitor(nudge.clone());
    loop {
        if mailbox.put(read(x11)) {
            wake();
        }
        let wait = if monitor.is_some() { SLOW } else { FAST };
        let mut next = nudges.recv_timeout(wait);
        // One change of the desktop's look arrives as several lines.
        while matches!(next, Ok(Nudge::Changed)) {
            next = match nudges.recv_timeout(SETTLE) {
                Err(RecvTimeoutError::Timeout) => break,
                other => other,
            };
        }
        match next {
            Ok(Nudge::MonitorEnded) => end(monitor.take()),
            Ok(Nudge::Stop) | Err(RecvTimeoutError::Disconnected) => {
                end(monitor.take());
                return;
            }
            Ok(Nudge::Changed) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Kills and reaps the monitor.
fn end(monitor: Option<Child>) {
    if let Some(mut child) = monitor {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Starts `gdbus monitor` on the portal, with a thread that turns its lines into nudges. `None`
/// when the tool is missing. The child ends with the calling thread, however that ends.
fn start_monitor(nudge: Sender<Nudge>) -> Option<Child> {
    let mut command = regia_core::program::command("gdbus");
    command
        .args(["monitor", "--session", "--dest", "org.freedesktop.portal.Desktop"])
        .args(["--object-path", "/org/freedesktop/portal/desktop"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::child_bind::bind_to_parent(&mut command);
    let mut child = command
        .spawn()
        .inspect_err(|err| tracing::debug!(target: "regia_platform", "no portal monitor: {err}"))
        .ok()?;
    let lines = BufReader::new(child.stdout.take()?).lines();
    let reader = std::thread::Builder::new()
        .name("regia-os-a11y-portal".into())
        .spawn(move || {
            for line in lines.map_while(Result::ok) {
                if is_setting_change(&line) && nudge.send(Nudge::Changed).is_err() {
                    return;
                }
            }
            let _ = nudge.send(Nudge::MonitorEnded);
        });
    if reader.is_err() {
        end(Some(child));
        return None;
    }
    Some(child)
}

/// Whether a `gdbus monitor` line reports a changed portal setting.
fn is_setting_change(line: &str) -> bool {
    line.contains("org.freedesktop.portal.Settings.SettingChanged")
}

/// The window is on X11 (through Xlib or XCB), as its display handle says: not where the
/// environment suggests it might be.
fn on_x11(display: Option<RawDisplayHandle>) -> bool {
    matches!(
        display,
        Some(RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_))
    )
}

fn read(x11: bool) -> OsAccessibilitySettings {
    // A Flatpak names itself in this file; it may run the desktop's own tools on the host.
    let sandboxed = std::path::Path::new("/.flatpak-info").exists();
    let current = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let settings = desktop(&current, sandboxed, said);
    in_window(settings, &current, x11, |name| std::env::var(name).ok()).sanitized()
}

/// The settings of a desktop called `current` (as `XDG_CURRENT_DESKTOP` names it), asking its tools
/// through `run`: the settings portal first (desktop-neutral; it says only what it has a preference
/// for), then the desktop's own. GNOME's schemas are asked only on GNOME and the desktops built on
/// it, where they are the desktop's settings.
///
/// `sandboxed` is the Flatpak: there the desktop's own tools would read the sandbox's defaults, so
/// they run on the host (`flatpak-spawn --host`); the portal is asked from inside.
fn desktop(
    current: &str,
    sandboxed: bool,
    run: impl Fn(&[&str]) -> Option<String>,
) -> OsAccessibilitySettings {
    let host = |command: &[&str]| {
        if sandboxed {
            run(&[&["flatpak-spawn", "--host"][..], command].concat())
        } else {
            run(command)
        }
    };
    let read = |namespace: &str, key: &str| {
        run(&[
            "gdbus",
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.ReadOne",
            namespace,
            key,
        ])
    };
    // 1 is "more contrast" or "reduced motion"; 0 is no preference, which says nothing.
    let portal = |key: &str| {
        read("org.freedesktop.appearance", key)
            .as_deref()
            .and_then(portal_uint)
            .filter(|value| *value == 1)
            .map(|_| true)
    };
    let names: Vec<String> = current.split(':').map(str::to_ascii_lowercase).collect();
    let is = |any: &[&str]| names.iter().any(|name| any.contains(&name.as_str()));
    let gnome = is(&GNOME_FAMILY);
    // Linux Mint names its session X-Cinnamon; Cinnamon keeps its own schemas.
    let cinnamon = is(&CINNAMON);
    let gsettings =
        |on: bool, schema: &str, key: &str| on.then(|| host(&["gsettings", "get", schema, key])).flatten();
    // Cinnamon's high contrast is its high-contrast theme (gsettings prints the name quoted).
    let cinnamon_contrast = || {
        gsettings(cinnamon, "org.cinnamon.desktop.interface", "gtk-theme")
            .map(|theme| theme.contains("HighContrast"))
    };
    // KDE switches animations off by making them take no time.
    let kde_motion = || {
        if !is(&["kde"]) {
            return None;
        }
        let ask = |tool: &str| {
            host(&[
                tool,
                "--file",
                "kdeglobals",
                "--group",
                "KDE",
                "--key",
                "AnimationDurationFactor",
            ])
        };
        let factor = ask("kreadconfig6").or_else(|| ask("kreadconfig5"))?;
        // Unset (printed as nothing) is the default speed.
        Some(factor.trim().parse::<f32>().is_ok_and(|factor| factor == 0.0))
    };
    // A setting of the desktop's own schemas, as its portal passes it on. GNOME's does; Cinnamon's
    // passes on none, so there the desktop's own tool answers.
    let portal_scale = |namespace: &str| {
        read(namespace, "text-scaling-factor")
            .as_deref()
            .and_then(portal_number)
    };
    let own_scale = |on: bool, schema: &str| {
        gsettings(on, schema, "text-scaling-factor")
            .as_deref()
            .and_then(number)
    };
    let text_scale = if cinnamon {
        portal_scale("org.cinnamon.desktop.interface")
            .or_else(|| own_scale(cinnamon, "org.cinnamon.desktop.interface"))
            .or_else(|| portal_scale("org.gnome.desktop.interface"))
    } else if gnome {
        portal_scale("org.gnome.desktop.interface")
            .or_else(|| own_scale(gnome, "org.gnome.desktop.interface"))
    } else {
        None
    };
    // GNOME's portal before the standard key (GNOME 46) passes on its animations switch.
    let gnome_portal_motion = || {
        gnome
            .then(|| read("org.gnome.desktop.interface", "enable-animations"))
            .flatten()
            .as_deref()
            .and_then(portal_boolean)
            .map(|on| !on)
    };
    let switch = |on: bool, schema: &str, key: &str| gsettings(on, schema, key).as_deref().and_then(boolean);
    OsAccessibilitySettings {
        high_contrast: portal("contrast")
            .or_else(cinnamon_contrast)
            .or_else(|| switch(gnome, "org.gnome.desktop.a11y.interface", "high-contrast")),
        text_scale,
        reduced_motion: portal("reduced-motion")
            .or_else(gnome_portal_motion)
            .or_else(kde_motion)
            // Cinnamon: desktop effects and window animations off.
            .or_else(|| switch(cinnamon, "org.cinnamon", "desktop-effects").map(|on| !on))
            .or_else(|| switch(gnome, "org.gnome.desktop.interface", "enable-animations").map(|on| !on)),
    }
}

/// GNOME and the desktops built on its settings schemas.
const GNOME_FAMILY: [&str; 5] = ["gnome", "unity", "budgie", "pantheon", "ubuntu"];
/// Cinnamon's session names.
const CINNAMON: [&str; 2] = ["cinnamon", "x-cinnamon"];

/// Drops the text size where the window's own scale already carries it: on X11 (`x11`, the window's
/// own display), GNOME's and Cinnamon's settings daemons turn the text size into the Xft DPI, which
/// winit reads as the window's scale factor (unless `WINIT_X11_SCALE_FACTOR` sets it outright).
/// Wayland and the other desktops keep the two apart. `var` reads the environment.
fn in_window(
    mut settings: OsAccessibilitySettings,
    current: &str,
    x11: bool,
    var: impl Fn(&str) -> Option<String>,
) -> OsAccessibilitySettings {
    let daemon = current.split(':').any(|name| {
        let name = name.to_ascii_lowercase();
        GNOME_FAMILY.contains(&name.as_str()) || CINNAMON.contains(&name.as_str())
    });
    let told = var("WINIT_X11_SCALE_FACTOR").is_some_and(|value| !value.is_empty());
    if x11 && daemon && !told {
        settings.text_scale = None;
    }
    settings
}

/// What `command` prints, where it runs and succeeds.
fn said(command: &[&str]) -> Option<String> {
    let (program, args) = command.split_first()?;
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A switch as the desktop's tools print it.
fn boolean(said: &str) -> Option<bool> {
    match said.trim() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

/// A scale as the desktop's tools print it (a double plainly or as `double 1.25`).
fn number(said: &str) -> Option<f32> {
    let said = said.trim();
    said.strip_prefix("double ")
        .unwrap_or(said)
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|scale| scale.is_finite() && *scale > 0.0)
}

/// The scale in a portal's answer as gdbus prints it: `(<1.25>,)`, `(<<1.25>>,)` or with its type
/// (`<double 1.25>`).
fn portal_number(said: &str) -> Option<f32> {
    number(portal_value(said)?)
}

/// A switch in a portal's answer as gdbus prints it: `(<<false>>,)`.
fn portal_boolean(said: &str) -> Option<bool> {
    boolean(portal_value(said)?)
}

/// What is inside the innermost `<…>` of a portal's answer.
fn portal_value(said: &str) -> Option<&str> {
    let inner = &said[said.rfind('<')? + 1..];
    Some(&inner[..inner.find('>')?])
}

/// The number in a portal's answer as gdbus prints it: `(<uint32 1>,)`, or `(<<uint32 1>>,)`.
fn portal_uint(said: &str) -> Option<u32> {
    let after = &said[said.find("uint32 ")? + "uint32 ".len()..];
    after.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const KDE_KEY: &str = "kreadconfig6 --file kdeglobals --group KDE --key AnimationDurationFactor";

    fn settings(
        high_contrast: Option<bool>,
        text_scale: Option<f32>,
        reduced_motion: Option<bool>,
    ) -> OsAccessibilitySettings {
        OsAccessibilitySettings {
            high_contrast,
            text_scale,
            reduced_motion,
        }
    }

    /// A desktop whose tools answer from `known` (a command's words joined by spaces); anything
    /// else is a tool that is not there. Every call is noted.
    fn answers(known: &[(&str, &str)], asked: &RefCell<Vec<String>>) -> impl Fn(&[&str]) -> Option<String> {
        let known: Vec<(String, String)> = known
            .iter()
            .map(|(c, out)| ((*c).to_owned(), (*out).to_owned()))
            .collect();
        move |command: &[&str]| {
            let command = command.join(" ");
            asked.borrow_mut().push(command.clone());
            known
                .iter()
                .find(|(ending, _)| command.ends_with(ending.as_str()))
                .map(|(_, out)| out.clone())
        }
    }

    #[test]
    fn what_the_tools_print_is_read_and_anything_else_is_none() {
        assert_eq!(
            ["1\n", "true\n", "0", " false ", "", "yes", "2"].map(boolean),
            [Some(true), Some(true), Some(false), Some(false), None, None, None]
        );
        assert_eq!(
            ["1.25\n", "double 1.5", "1", "", "NaN", "-1", "0", "big"].map(number),
            [Some(1.25), Some(1.5), Some(1.0), None, None, None, None, None]
        );
        assert_eq!(
            ["(<uint32 1>,)\n", "(<<uint32 0>>,)", "()", "Error: no such key"].map(portal_uint),
            [Some(1), Some(0), None, None]
        );
        assert_eq!(
            ["(<1.25>,)\n", "(<<1.5>>,)", "(<double 2.0>,)", "()", "(<0.0>,)"].map(portal_number),
            [Some(1.25), Some(1.5), Some(2.0), None, None]
        );
    }

    #[test]
    fn a_monitor_line_about_a_setting_triggers_a_read() {
        assert!(is_setting_change(
            "/org/freedesktop/portal/desktop: org.freedesktop.portal.Settings.SettingChanged \
             ('org.freedesktop.appearance', 'contrast', <uint32 1>)"
        ));
        assert!(!is_setting_change(
            "Monitoring signals on object /org/freedesktop/portal/desktop"
        ));
    }

    #[test]
    fn kde_is_read_from_the_portal_and_its_own_settings() {
        let asked = RefCell::new(Vec::new());
        let plasma = [
            ("org.freedesktop.appearance contrast", "(<uint32 1>,)"),
            (KDE_KEY, "0\n"),
        ];
        assert_eq!(
            desktop("KDE", false, answers(&plasma, &asked)),
            settings(Some(true), None, Some(true))
        );
        assert!(
            asked
                .borrow()
                .iter()
                .all(|c| !c.starts_with("gsettings") && !c.contains("text-scaling-factor")),
            "GNOME is not asked off GNOME: {:?}",
            asked.borrow()
        );
        // Animations at their speed, and a portal with no preference, say off and nothing.
        let normal = [
            ("org.freedesktop.appearance contrast", "(<uint32 0>,)"),
            (KDE_KEY, "1\n"),
        ];
        assert_eq!(
            desktop("KDE", false, answers(&normal, &asked)),
            settings(None, None, Some(false))
        );
        assert_eq!(
            desktop("XFCE", false, answers(&[], &asked)),
            OsAccessibilitySettings::default()
        );
    }

    #[test]
    fn cinnamon_is_read_from_its_own_schemas_under_either_session_name() {
        let asked = RefCell::new(Vec::new());
        let mint = [
            (
                "gsettings get org.cinnamon.desktop.interface text-scaling-factor",
                "1.3\n",
            ),
            (
                "gsettings get org.cinnamon.desktop.interface gtk-theme",
                "'HighContrast'\n",
            ),
            ("gsettings get org.cinnamon desktop-effects", "false\n"),
        ];
        for session in ["X-Cinnamon", "Cinnamon"] {
            asked.borrow_mut().clear();
            assert_eq!(
                desktop(session, false, answers(&mint, &asked)),
                settings(Some(true), Some(1.3), Some(true)),
                "{session}"
            );
            assert!(
                asked
                    .borrow()
                    .iter()
                    .all(|c| !c.starts_with("gsettings get org.gnome")),
                "{session}: {:?}",
                asked.borrow()
            );
        }
        // A portal that passes on only GNOME's namespace.
        let gnome_only = [(
            "ReadOne org.gnome.desktop.interface text-scaling-factor",
            "(<1.4>,)\n",
        )];
        assert_eq!(
            desktop("X-Cinnamon", false, answers(&gnome_only, &asked)).text_scale,
            Some(1.4)
        );
    }

    #[test]
    fn gnome_is_read_from_its_schemas_where_the_portal_has_no_preference() {
        let asked = RefCell::new(Vec::new());
        let gnome = [
            (
                "gsettings get org.gnome.desktop.a11y.interface high-contrast",
                "true\n",
            ),
            (
                "gsettings get org.gnome.desktop.interface text-scaling-factor",
                "1.25\n",
            ),
            (
                "gsettings get org.gnome.desktop.interface enable-animations",
                "false\n",
            ),
        ];
        assert_eq!(
            desktop("ubuntu:GNOME", false, answers(&gnome, &asked)),
            settings(Some(true), Some(1.25), Some(true))
        );
        // The portal's preference comes first.
        let portal = [
            ("org.freedesktop.appearance reduced-motion", "(<uint32 1>,)"),
            (
                "ReadOne org.gnome.desktop.interface text-scaling-factor",
                "(<<1.5>>,)\n",
            ),
            (
                "gsettings get org.gnome.desktop.interface text-scaling-factor",
                "1.0\n",
            ),
            (
                "gsettings get org.gnome.desktop.interface enable-animations",
                "true\n",
            ),
        ];
        assert_eq!(
            desktop("GNOME", false, answers(&portal, &asked)),
            settings(None, Some(1.5), Some(true))
        );
        // GNOME 46 has no standard key yet, but passes its animations switch on.
        let older = [(
            "ReadOne org.gnome.desktop.interface enable-animations",
            "(<<false>>,)\n",
        )];
        assert_eq!(
            desktop("GNOME", true, answers(&older, &asked)).reduced_motion,
            Some(true)
        );
    }

    #[test]
    fn in_a_flatpak_the_desktops_own_tools_run_on_the_host() {
        let asked = RefCell::new(Vec::new());
        let mint = [
            (
                "--host gsettings get org.cinnamon.desktop.interface text-scaling-factor",
                "1.3\n",
            ),
            ("--host gsettings get org.cinnamon desktop-effects", "false\n"),
            (
                "gsettings get org.cinnamon.desktop.interface text-scaling-factor",
                "1.0\n",
            ),
        ];
        assert_eq!(
            desktop("X-Cinnamon", true, answers(&mint, &asked)),
            settings(None, Some(1.3), Some(true))
        );
        assert!(
            asked
                .borrow()
                .iter()
                .filter(|c| c.contains("gsettings"))
                .all(|c| c.starts_with("flatpak-spawn --host gsettings")),
            "{:?}",
            asked.borrow()
        );
        asked.borrow_mut().clear();
        assert_eq!(
            desktop("X-Cinnamon", false, answers(&mint, &asked)).text_scale,
            Some(1.0)
        );
        assert!(asked.borrow().iter().all(|c| !c.starts_with("flatpak-spawn")));
    }

    #[test]
    fn a_text_size_already_in_the_x11_window_scale_is_not_reported_again() {
        use winit::raw_window_handle::{WaylandDisplayHandle, XcbDisplayHandle, XlibDisplayHandle};
        let xlib = Some(RawDisplayHandle::Xlib(XlibDisplayHandle::new(None, 0)));
        let xcb = Some(RawDisplayHandle::Xcb(XcbDisplayHandle::new(None, 0)));
        let wayland = Some(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
            std::ptr::NonNull::dangling(),
        )));
        assert!(on_x11(xlib) && on_x11(xcb) && !on_x11(wayland) && !on_x11(None));

        let read = settings(Some(true), Some(1.25), None);
        let scale = |current: &str, display| in_window(read, current, on_x11(display), |_| None).text_scale;
        for current in ["X-Cinnamon", "Cinnamon", "ubuntu:GNOME", "GNOME"] {
            assert_eq!(scale(current, xlib), None, "{current}");
            assert_eq!(scale(current, wayland), Some(1.25), "{current} on Wayland");
        }
        assert_eq!(scale("KDE", xlib), Some(1.25));
        // Told the window's scale outright, winit leaves the DPI alone.
        let told = |name: &str| (name == "WINIT_X11_SCALE_FACTOR").then(|| "1".to_owned());
        assert_eq!(in_window(read, "GNOME", true, told), read);
    }

    #[test]
    fn dropping_the_watcher_ends_its_thread() {
        let (nudge, nudges) = channel();
        nudge.send(Nudge::Stop).expect("the watcher holds the receiver");
        let mailbox = Mailbox::default();
        watch(false, &mailbox, &nudge, &nudges, &|| {});
    }
}
