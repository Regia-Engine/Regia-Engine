// SPDX-License-Identifier: MPL-2.0
//! The line icons (ADR-16115): the owner's house set (`assets/icons/house`, 80 icons) and the
//! editor additions drawn in the same style (`assets/icons/editor`), as SVG text. Every icon sits on
//! a 24-unit grid with a 1.5-unit round-capped `currentColor` stroke and no fill of its own.
//!
//! [`Icon::svg`] gives the source for any SVG renderer. With the `egui` feature, `icon_image` draws
//! an icon as an egui texture and `controls` puts it on buttons.
//!
//! ```
//! use regia_style::icons::Icon;
//!
//! assert!(Icon::Folder.svg().contains("currentColor"));
//! assert_eq!(Icon::Folder.path(), "house/folder.svg");
//! ```

/// Where an icon's drawing comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconOrigin {
    /// The owner's house icon set, copied unmodified (`assets/icons/house`).
    House,
    /// Drawn for the Regia editor in the house style (`assets/icons/editor`).
    Editor,
}

impl IconOrigin {
    /// `house` or `editor`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::House => "house",
            Self::Editor => "editor",
        }
    }
}

macro_rules! icons {
    ($($variant:ident: $origin:ident, $name:literal, $path:literal;)*) => {
        /// A line icon. [`Icon::name`] is its file name without `.svg`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Icon {
            $(
                #[doc = concat!("`", $name, "` (`assets/icons/", $path, "`).")]
                $variant,
            )*
        }

        impl Icon {
            /// Every icon: the house set first, then the editor additions, each by name.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// The icon's name: its SVG file name without the extension.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Where the drawing comes from.
            #[must_use]
            pub const fn origin(self) -> IconOrigin {
                match self {
                    $(Self::$variant => IconOrigin::$origin,)*
                }
            }

            /// The SVG file's path under `crates/regia_style/assets/icons`.
            #[must_use]
            pub const fn path(self) -> &'static str {
                match self {
                    $(Self::$variant => $path,)*
                }
            }

            /// The SVG source, compiled in.
            #[must_use]
            pub const fn svg(self) -> &'static str {
                match self {
                    $(Self::$variant => include_str!(concat!("../assets/icons/", $path)),)*
                }
            }
        }
    };
}

icons! {
    ArrowDown: House, "arrow-down", "house/arrow-down.svg";
    ArrowLeft: House, "arrow-left", "house/arrow-left.svg";
    ArrowRight: House, "arrow-right", "house/arrow-right.svg";
    ArrowUp: House, "arrow-up", "house/arrow-up.svg";
    Attach: House, "attach", "house/attach.svg";
    Battery: House, "battery", "house/battery.svg";
    Bell: House, "bell", "house/bell.svg";
    Calendar: House, "calendar", "house/calendar.svg";
    Camera: House, "camera", "house/camera.svg";
    Chat: House, "chat", "house/chat.svg";
    Check: House, "check", "house/check.svg";
    ChevronDown: House, "chevron-down", "house/chevron-down.svg";
    ChevronLeft: House, "chevron-left", "house/chevron-left.svg";
    ChevronRight: House, "chevron-right", "house/chevron-right.svg";
    ChevronUp: House, "chevron-up", "house/chevron-up.svg";
    Clock: House, "clock", "house/clock.svg";
    Close: House, "close", "house/close.svg";
    Code: House, "code", "house/code.svg";
    Copy: House, "copy", "house/copy.svg";
    Download: House, "download", "house/download.svg";
    Drag: House, "drag", "house/drag.svg";
    Edit: House, "edit", "house/edit.svg";
    Error: House, "error", "house/error.svg";
    Expand: House, "expand", "house/expand.svg";
    External: House, "external", "house/external.svg";
    Eye: House, "eye", "house/eye.svg";
    EyeOff: House, "eye-off", "house/eye-off.svg";
    File: House, "file", "house/file.svg";
    Filter: House, "filter", "house/filter.svg";
    Folder: House, "folder", "house/folder.svg";
    Grid: House, "grid", "house/grid.svg";
    Home: House, "home", "house/home.svg";
    Image: House, "image", "house/image.svg";
    Info: House, "info", "house/info.svg";
    Key: House, "key", "house/key.svg";
    Link: House, "link", "house/link.svg";
    List: House, "list", "house/list.svg";
    Lock: House, "lock", "house/lock.svg";
    Logout: House, "logout", "house/logout.svg";
    Mail: House, "mail", "house/mail.svg";
    MapPin: House, "map-pin", "house/map-pin.svg";
    Menu: House, "menu", "house/menu.svg";
    Mic: House, "mic", "house/mic.svg";
    Minus: House, "minus", "house/minus.svg";
    Moon: House, "moon", "house/moon.svg";
    More: House, "more", "house/more.svg";
    MoreVertical: House, "more-vertical", "house/more-vertical.svg";
    Mute: House, "mute", "house/mute.svg";
    Next: House, "next", "house/next.svg";
    Ok: House, "ok", "house/ok.svg";
    Pause: House, "pause", "house/pause.svg";
    Phone: House, "phone", "house/phone.svg";
    Pin: House, "pin", "house/pin.svg";
    Play: House, "play", "house/play.svg";
    Plus: House, "plus", "house/plus.svg";
    Power: House, "power", "house/power.svg";
    Previous: House, "previous", "house/previous.svg";
    Redo: House, "redo", "house/redo.svg";
    Refresh: House, "refresh", "house/refresh.svg";
    Search: House, "search", "house/search.svg";
    Send: House, "send", "house/send.svg";
    Server: House, "server", "house/server.svg";
    Settings: House, "settings", "house/settings.svg";
    Share: House, "share", "house/share.svg";
    Shield: House, "shield", "house/shield.svg";
    Sidebar: House, "sidebar", "house/sidebar.svg";
    Sort: House, "sort", "house/sort.svg";
    Stop: House, "stop", "house/stop.svg";
    Sun: House, "sun", "house/sun.svg";
    Sync: House, "sync", "house/sync.svg";
    Terminal: House, "terminal", "house/terminal.svg";
    Trash: House, "trash", "house/trash.svg";
    Undo: House, "undo", "house/undo.svg";
    Unlock: House, "unlock", "house/unlock.svg";
    Upload: House, "upload", "house/upload.svg";
    User: House, "user", "house/user.svg";
    Users: House, "users", "house/users.svg";
    Volume: House, "volume", "house/volume.svg";
    Warn: House, "warn", "house/warn.svg";
    Wifi: House, "wifi", "house/wifi.svg";
    Audio: Editor, "audio", "editor/audio.svg";
    Collider: Editor, "collider", "editor/collider.svg";
    Global: Editor, "global", "editor/global.svg";
    Import: Editor, "import", "editor/import.svg";
    Light: Editor, "light", "editor/light.svg";
    Local: Editor, "local", "editor/local.svg";
    Mesh: Editor, "mesh", "editor/mesh.svg";
    Move: Editor, "move", "editor/move.svg";
    Particle: Editor, "particle", "editor/particle.svg";
    PhysicsBody: Editor, "physics-body", "editor/physics-body.svg";
    Prefab: Editor, "prefab", "editor/prefab.svg";
    Project: Editor, "project", "editor/project.svg";
    Rotate: Editor, "rotate", "editor/rotate.svg";
    Scale: Editor, "scale", "editor/scale.svg";
    Scan: Editor, "scan", "editor/scan.svg";
    Scene: Editor, "scene", "editor/scene.svg";
    Script: Editor, "script", "editor/script.svg";
    Select: Editor, "select", "editor/select.svg";
    Snap: Editor, "snap", "editor/snap.svg";
    Star: Editor, "star", "editor/star.svg";
    StarFilled: Editor, "star-filled", "editor/star-filled.svg";
    Step: Editor, "step", "editor/step.svg";
    WarningBadge: Editor, "warning-badge", "editor/warning-badge.svg";
}

impl Icon {
    /// The icon named `name` (its file name without `.svg`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|icon| icon.name() == name)
    }
}

#[cfg(test)]
mod tests;
