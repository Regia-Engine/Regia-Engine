// SPDX-License-Identifier: MIT-0
//! `regia_quick` UI for Regia Companion (ADR-16863).
//!
//! Renders four US-English screens using theme tokens and the bundled unmodified SVG icons
//! (`icons.rs`, ADR-16630):
//! 1. **Home**: game list from manifests (display name, icon hash, package id), Scan QR Code CTA,
//!    and manual pairing-code fallback.
//! 2. **Receiving**: encrypted LAN progress bar, resume state indicator, peer info, and Cancel /
//!    Resume controls.
//! 3. **Hand-off Result**: verification details, platform hand-off action (Android `IMPORT_BUNDLE`
//!    / iOS `.regiabundle` share sheet / desktop sink), explicit import confirmation before delete,
//!    and retry / done actions.
//! 4. **Settings**: storage used, Clear Cache, zero-data-collection privacy note, and About /
//!    Licences (with the bundled icon licence and SHA-256 inventory).

use regia::platform::{Clipboard, MouseButton, SafeArea, TouchPhase};
use regia_quick::Quick;
use regia_quick::color::{srgb_u8, srgba_u8};
use regia_quick::prelude::*;

use crate::icons::{ICON_INVENTORY, IconId, LICENCE_EDITOR, LICENCE_HOUSE, draw_icon};
use crate::state::{CompanionCore, ResumeState, Screen, SettingsSection, TransferPhase, format_bytes};
use crate::{APP_ID, APP_NAME, APP_VERSION, PUBLISHER};

/// Color tokens used to style cards, text, accents, and SVG icons (`currentColor`).
#[derive(Debug, Clone, Copy)]
pub struct ThemeTokens {
    /// Window backdrop.
    pub bg: Color,
    /// Elevated card surface.
    pub surface: Color,
    /// Subtle nested panel surface.
    pub surface_alt: Color,
    /// Hairline border around cards and pills.
    pub border: Color,
    /// Primary text and high-emphasis icons.
    pub text: Color,
    /// Secondary captions and metadata text.
    pub text_muted: Color,
    /// Primary interactive accent (Scan CTA, active tab, progress fill).
    pub accent: Color,
    /// Text/icon color drawn over [`Self::accent`].
    pub on_accent: Color,
    /// Positive / verified / completed status tint.
    pub success: Color,
    /// Warning / awaiting-confirmation / reconnecting status tint.
    pub warning: Color,
    /// Error / destructive action tint.
    pub danger: Color,
    /// Soft accent badge fill.
    pub accent_soft: Color,
}

impl ThemeTokens {
    /// Default dark slate palette matching the Regia visual language.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            bg: srgb_u8(14, 17, 23),
            surface: srgb_u8(22, 27, 36),
            surface_alt: srgb_u8(30, 36, 48),
            border: srgba_u8(148, 163, 184, 52),
            text: srgb_u8(241, 245, 249),
            text_muted: srgb_u8(148, 163, 184),
            accent: srgb_u8(45, 212, 191),
            on_accent: srgb_u8(9, 20, 22),
            success: srgb_u8(52, 211, 153),
            warning: srgb_u8(251, 191, 36),
            danger: srgb_u8(248, 113, 113),
            accent_soft: srgba_u8(45, 212, 191, 34),
        }
    }

    /// Light theme palette selected when the host OS requests light appearance.
    #[must_use]
    pub fn light() -> Self {
        Self {
            bg: srgb_u8(244, 246, 250),
            surface: srgb_u8(255, 255, 255),
            surface_alt: srgb_u8(236, 240, 247),
            border: srgba_u8(15, 23, 42, 36),
            text: srgb_u8(15, 23, 42),
            text_muted: srgb_u8(71, 85, 105),
            accent: srgb_u8(13, 148, 136),
            on_accent: srgb_u8(255, 255, 255),
            success: srgb_u8(5, 150, 105),
            warning: srgb_u8(217, 119, 6),
            danger: srgb_u8(220, 38, 38),
            accent_soft: srgba_u8(13, 148, 136, 28),
        }
    }
}

/// Interactive UI action dispatched when a button is tapped or clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    /// Switch to Home screen.
    NavHome,
    /// Switch to Settings overview.
    NavSettings,
    /// Open About & Licences inside Settings.
    OpenAboutLicences,
    /// Launch the platform QR scanner.
    ScanQr,
    /// Toggle manual pairing URI / 64-hex key drawer.
    ToggleManualEntry,
    /// Paste clipboard text into the manual pairing input field.
    PasteManualInput,
    /// Start receiving from the manual pairing input buffer.
    SubmitManualInput,
    /// Cancel an active transfer.
    CancelTransfer,
    /// Resume a paused transfer from partial files.
    ResumeTransfer,
    /// Hand off the verified bundle via Android intent / iOS share sheet / desktop sink.
    ForwardBundle,
    /// Confirm that the target game imported the bundle and delete the staged file.
    ConfirmImport,
    /// Clear idle cached and partial files from the staging folder.
    ClearCache,
    /// Return to Home from Hand-off Result.
    DoneToHome,
}

#[derive(Debug, Clone, Copy)]
struct HitRect {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    action: UiAction,
}

impl HitRect {
    fn from_center(center: Vec2, w: f32, h: f32, action: UiAction) -> Self {
        Self {
            min_x: center.x - w * 0.5,
            max_x: center.x + w * 0.5,
            min_y: center.y - h * 0.5,
            max_y: center.y + h * 0.5,
            action,
        }
    }

    fn contains(self, p: Vec2) -> bool {
        p.x >= self.min_x && p.x <= self.max_x && p.y >= self.min_y && p.y <= self.max_y
    }
}

/// Per-frame interactive UI state (hit targets, theme polarity, keyboard focus).
#[derive(Resource, Debug, Default)]
pub struct CompanionUiState {
    /// `true` for dark palette (default), `false` for light palette.
    pub dark_mode: bool,
    /// Last-drawn interactive buttons in `regia_quick` logical coordinates.
    hits: Vec<HitRect>,
    /// Count of frames rendered through [`render_companion_ui`].
    pub rendered_frames: u64,
}

impl CompanionUiState {
    /// Creates UI state defaulting to dark appearance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dark_mode: true,
            hits: Vec::new(),
            rendered_frames: 0,
        }
    }

    /// Number of interactive targets laid out in the previous frame.
    #[must_use]
    pub fn hit_count(&self) -> usize {
        self.hits.len()
    }

    /// Resolves a logical tap or click position to a [`UiAction`].
    #[must_use]
    pub fn hit_test(&self, pos: Vec2) -> Option<UiAction> {
        self.hits.iter().rev().find(|h| h.contains(pos)).map(|h| h.action)
    }
}

/// Handles pointer clicks, touch taps, and basic keyboard navigation against the previous frame's
/// hit targets.
pub fn handle_ui_input(
    q: &Quick,
    ui: &CompanionUiState,
    core: &mut CompanionCore,
    clipboard: Option<&Clipboard>,
    typed_text: &[String],
) {
    if core.manual_entry_open() {
        for chunk in typed_text {
            for ch in chunk.chars() {
                if !ch.is_control() && core.manual_input().len() < 4096 {
                    core.manual_input_mut().push(ch);
                }
            }
        }
        if q.key_pressed("Backspace") {
            core.manual_input_mut().pop();
        }
        if q.key_pressed("Enter") {
            let _ = core.submit_manual_input();
            return;
        }
    }

    let mut tap_pos: Option<Vec2> = None;
    for touch in q.touches() {
        if touch.phase == TouchPhase::Started {
            tap_pos = Some(touch.position);
            break;
        }
    }
    if tap_pos.is_none() && q.mouse_pressed(MouseButton::Left) {
        tap_pos = Some(q.mouse());
    }

    if let Some(pos) = tap_pos
        && let Some(action) = ui.hit_test(pos)
    {
        apply_action(action, core, clipboard);
    }
}

/// Executes one [`UiAction`] against `core`.
pub fn apply_action(action: UiAction, core: &mut CompanionCore, clipboard: Option<&Clipboard>) {
    match action {
        UiAction::NavHome => core.navigate(Screen::Home, false),
        UiAction::NavSettings => core.navigate(Screen::Settings, false),
        UiAction::OpenAboutLicences => core.navigate(Screen::Settings, true),
        UiAction::ScanQr => {
            if let Err(err) = core.start_qr_scan() {
                tracing::warn!(target: "companion_app", "scan start failed: {err}");
            }
        }
        UiAction::ToggleManualEntry => {
            let next = !core.manual_entry_open();
            core.set_manual_entry_open(next);
        }
        UiAction::PasteManualInput => {
            if let Some(cb) = clipboard
                && let Ok(text) = cb.get_text()
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let buf = core.manual_input_mut();
                    buf.clear();
                    buf.push_str(trimmed);
                }
            }
        }
        UiAction::SubmitManualInput => {
            if let Err(err) = core.submit_manual_input() {
                tracing::warn!(target: "companion_app", "manual receive failed: {err}");
            }
        }
        UiAction::CancelTransfer => {
            let _ = core.cancel_transfer();
        }
        UiAction::ResumeTransfer => {
            if let Err(err) = core.resume_transfer() {
                tracing::warn!(target: "companion_app", "resume failed: {err}");
            }
        }
        UiAction::ForwardBundle => {
            if let Err(err) = core.forward_pending() {
                tracing::warn!(target: "companion_app", "forward failed: {err}");
            }
        }
        UiAction::ConfirmImport => {
            if let Err(err) = core.confirm_import() {
                tracing::warn!(target: "companion_app", "confirm import failed: {err}");
            }
        }
        UiAction::ClearCache => {
            if let Err(err) = core.clear_cache() {
                tracing::warn!(target: "companion_app", "clear cache failed: {err}");
            }
        }
        UiAction::DoneToHome => core.navigate(Screen::Home, false),
    }
}

/// Draws the active Regia Companion screen into `draw` and updates `ui.hits`.
pub fn render_companion_ui(
    draw: &Draw,
    window_size: Vec2,
    safe_area: SafeArea,
    scale_factor: f32,
    core: &CompanionCore,
    ui: &mut CompanionUiState,
) {
    let _span = tracing::debug_span!(target: "companion_app", "companion.view").entered();
    let theme = if ui.dark_mode {
        ThemeTokens::dark()
    } else {
        ThemeTokens::light()
    };
    ui.hits.clear();
    ui.rendered_frames = ui.rendered_frames.saturating_add(1);

    draw.background().color(theme.bg);

    let scale = scale_factor.max(1.0);
    let inset_left = safe_area.left as f32 / scale;
    let inset_right = safe_area.right as f32 / scale;
    let inset_top = safe_area.top as f32 / scale;
    let inset_bottom = safe_area.bottom as f32 / scale;

    let win_w = window_size.x.max(320.0);
    let win_h = window_size.y.max(480.0);
    let content_w = (win_w - 32.0 - inset_left - inset_right).clamp(280.0, 560.0);
    let top_y = win_h * 0.5 - inset_top.max(16.0);
    let bottom_y = -win_h * 0.5 + inset_bottom.max(12.0);
    let nav_h = 62.0;

    match core.screen() {
        Screen::Home => draw_home(draw, &theme, core, ui, content_w, top_y, bottom_y + nav_h + 12.0),
        Screen::Receiving => draw_receiving(draw, &theme, core, ui, content_w, top_y),
        Screen::HandoffResult => draw_handoff_result(draw, &theme, core, ui, content_w, top_y),
        Screen::Settings => match core.settings_section() {
            SettingsSection::Overview => draw_settings_overview(draw, &theme, core, ui, content_w, top_y),
            SettingsSection::AboutLicences => draw_settings_about(draw, &theme, ui, content_w, top_y),
        },
    }

    draw_bottom_nav(draw, &theme, core.screen(), ui, win_w, bottom_y, nav_h);
}

fn draw_home(
    draw: &Draw,
    theme: &ThemeTokens,
    core: &CompanionCore,
    ui: &mut CompanionUiState,
    w: f32,
    top_y: f32,
    min_y: f32,
) {
    let mut y = top_y - 26.0;
    // Header bar
    draw_text_left(
        draw,
        APP_NAME,
        Vec2::new(-w * 0.5, y),
        w * 0.65,
        28.0,
        24,
        theme.text,
    );
    // LAN-direct badge on the right
    let pill_w = 114.0;
    let pill_c = Vec2::new(w * 0.5 - pill_w * 0.5, y);
    draw_card(draw, pill_c, pill_w, 28.0, theme.accent_soft, theme.border);
    draw_icon(
        draw,
        IconId::Wifi,
        Vec2::new(pill_c.x - 38.0, y),
        16.0,
        theme.accent,
    );
    draw_text_left(
        draw,
        "LAN Direct",
        Vec2::new(pill_c.x - 24.0, y),
        84.0,
        24.0,
        12,
        theme.accent,
    );

    y -= 26.0;
    draw_text_left(
        draw,
        "Pull verified game bundles from your computer. No account or cloud.",
        Vec2::new(-w * 0.5, y),
        w,
        20.0,
        13,
        theme.text_muted,
    );

    // Primary Scan QR button
    y -= 52.0;
    let scan_h = 56.0;
    let scan_c = Vec2::new(0.0, y);
    draw_card(draw, scan_c, w, scan_h, theme.accent, theme.accent);
    draw_icon(
        draw,
        IconId::Scan,
        Vec2::new(-w * 0.5 + 32.0, y),
        24.0,
        theme.on_accent,
    );
    draw_text_left(
        draw,
        "Scan Pairing QR Code",
        Vec2::new(-w * 0.5 + 56.0, y + 6.0),
        w - 104.0,
        22.0,
        17,
        theme.on_accent,
    );
    draw_text_left(
        draw,
        "Encrypted transfer over local Wi-Fi",
        Vec2::new(-w * 0.5 + 56.0, y - 12.0),
        w - 104.0,
        18.0,
        12,
        theme.on_accent,
    );
    draw_icon(
        draw,
        IconId::Camera,
        Vec2::new(w * 0.5 - 28.0, y),
        20.0,
        theme.on_accent,
    );
    ui.hits
        .push(HitRect::from_center(scan_c, w, scan_h, UiAction::ScanQr));

    // Secondary Manual Key / URI toggle
    y -= 54.0;
    let manual_h = 42.0;
    let manual_c = Vec2::new(0.0, y);
    draw_card(draw, manual_c, w, manual_h, theme.surface, theme.border);
    draw_icon(
        draw,
        IconId::Key,
        Vec2::new(-w * 0.5 + 24.0, y),
        18.0,
        theme.text_muted,
    );
    let manual_label = if core.manual_entry_open() {
        "Hide Manual Pairing Entry"
    } else {
        "Enter Pairing Code Manually"
    };
    draw_text_left(
        draw,
        manual_label,
        Vec2::new(-w * 0.5 + 46.0, y),
        w - 84.0,
        24.0,
        14,
        theme.text,
    );
    draw_icon(
        draw,
        IconId::ChevronRight,
        Vec2::new(w * 0.5 - 22.0, y),
        16.0,
        theme.text_muted,
    );
    ui.hits.push(HitRect::from_center(
        manual_c,
        w,
        manual_h,
        UiAction::ToggleManualEntry,
    ));

    if core.manual_entry_open() {
        y -= 66.0;
        let box_h = 84.0;
        let box_c = Vec2::new(0.0, y);
        draw_card(draw, box_c, w, box_h, theme.surface_alt, theme.border);
        let preview = if core.manual_input().is_empty() {
            "Paste a regia-companion:1 URI or 64-hex key..."
        } else {
            core.manual_input()
        };
        let preview_color = if core.manual_input().is_empty() {
            theme.text_muted
        } else {
            theme.text
        };
        draw_text_left(
            draw,
            preview,
            Vec2::new(-w * 0.5 + 14.0, y + 18.0),
            w - 28.0,
            24.0,
            12,
            preview_color,
        );
        let btn_w = (w - 36.0) * 0.5;
        let paste_c = Vec2::new(-btn_w * 0.5 - 6.0, y - 18.0);
        let go_c = Vec2::new(btn_w * 0.5 + 6.0, y - 18.0);
        draw_button(
            draw,
            theme,
            paste_c,
            btn_w,
            32.0,
            "Paste",
            None,
            false,
            ui,
            UiAction::PasteManualInput,
        );
        draw_button(
            draw,
            theme,
            go_c,
            btn_w,
            32.0,
            "Connect",
            Some(IconId::Download),
            true,
            ui,
            UiAction::SubmitManualInput,
        );
        y -= 24.0;
    }

    if let Some(banner) = core.status_banner() {
        y -= 36.0;
        let b_c = Vec2::new(0.0, y);
        draw_card(draw, b_c, w, 34.0, theme.surface_alt, theme.border);
        draw_text_left(
            draw,
            banner,
            Vec2::new(-w * 0.5 + 14.0, y),
            w - 28.0,
            24.0,
            12,
            theme.text,
        );
    }

    // Games section
    y -= 40.0;
    let count = core.games().len();
    let heading = format!("Games ({count})");
    draw_text_left(draw, &heading, Vec2::new(-w * 0.5, y), w, 24.0, 16, theme.text);

    if core.games().is_empty() {
        y -= 66.0;
        let empty_c = Vec2::new(0.0, y);
        draw_card(draw, empty_c, w, 100.0, theme.surface, theme.border);
        draw_icon(
            draw,
            IconId::Folder,
            Vec2::new(0.0, y + 20.0),
            26.0,
            theme.text_muted,
        );
        draw_text_center(
            draw,
            "No games paired yet",
            Vec2::new(0.0, y - 8.0),
            w - 24.0,
            20.0,
            14,
            theme.text,
        );
        draw_text_center(
            draw,
            "Games appear here automatically after you verify their first bundle.",
            Vec2::new(0.0, y - 28.0),
            w - 32.0,
            24.0,
            12,
            theme.text_muted,
        );
    } else {
        let row_h = 70.0;
        for game in core.games() {
            y -= row_h * 0.5 + 14.0;
            if y - row_h * 0.5 < min_y {
                break;
            }
            let row_c = Vec2::new(0.0, y);
            draw_card(draw, row_c, w, row_h, theme.surface, theme.border);
            draw_icon(
                draw,
                IconId::Project,
                Vec2::new(-w * 0.5 + 28.0, y),
                24.0,
                theme.accent,
            );
            draw_text_left(
                draw,
                &game.display_name,
                Vec2::new(-w * 0.5 + 54.0, y + 14.0),
                w - 96.0,
                22.0,
                15,
                theme.text,
            );
            let pkg_label = if game.package_id.is_empty() {
                game.game_id.as_str()
            } else {
                game.package_id.as_str()
            };
            let short_icon: String = game.icon_hash.chars().take(12).collect();
            let meta = format!("{pkg_label}  |  icon {short_icon}  |  {}x", game.handoff_count);
            draw_text_left(
                draw,
                &meta,
                Vec2::new(-w * 0.5 + 54.0, y - 10.0),
                w - 96.0,
                20.0,
                11,
                theme.text_muted,
            );
            draw_icon(
                draw,
                IconId::ChevronRight,
                Vec2::new(w * 0.5 - 22.0, y),
                16.0,
                theme.text_muted,
            );
            y -= row_h * 0.5;
        }
    }
}

fn draw_receiving(
    draw: &Draw,
    theme: &ThemeTokens,
    core: &CompanionCore,
    ui: &mut CompanionUiState,
    w: f32,
    top_y: f32,
) {
    let t = core.transfer();
    let mut y = top_y - 26.0;
    draw_text_left(
        draw,
        "Receiving Bundle",
        Vec2::new(-w * 0.5, y),
        w,
        28.0,
        22,
        theme.text,
    );

    // Main transfer card
    y -= 130.0;
    let card_h = 210.0;
    let card_c = Vec2::new(0.0, y);
    draw_card(draw, card_c, w, card_h, theme.surface, theme.border);

    let title = t
        .game_display_name
        .as_deref()
        .or(t.game_id.as_deref())
        .unwrap_or("Connecting to desktop game...");
    draw_icon(
        draw,
        IconId::Download,
        Vec2::new(-w * 0.5 + 28.0, y + 72.0),
        22.0,
        theme.accent,
    );
    draw_text_left(
        draw,
        title,
        Vec2::new(-w * 0.5 + 52.0, y + 72.0),
        w - 72.0,
        24.0,
        17,
        theme.text,
    );

    // Resume state badge
    let (resume_icon, resume_color) = match t.resume_state {
        ResumeState::Fresh => (IconId::Shield, theme.accent),
        ResumeState::ResumingPartial => (IconId::Sync, theme.success),
        ResumeState::Reconnecting => (IconId::Sync, theme.warning),
        ResumeState::Paused => (IconId::Pause, theme.warning),
    };
    draw_icon(
        draw,
        resume_icon,
        Vec2::new(-w * 0.5 + 26.0, y + 36.0),
        16.0,
        resume_color,
    );
    draw_text_left(
        draw,
        t.resume_state.label(),
        Vec2::new(-w * 0.5 + 46.0, y + 36.0),
        w - 64.0,
        20.0,
        13,
        resume_color,
    );

    // Progress bar
    let bar_w = w - 36.0;
    let bar_h = 14.0;
    let bar_y = y;
    draw_card(
        draw,
        Vec2::new(0.0, bar_y),
        bar_w,
        bar_h,
        theme.surface_alt,
        theme.border,
    );
    let frac = if t.total_bytes > 0 {
        (t.received_bytes as f64 / t.total_bytes as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let fill_w = (bar_w * frac).max(0.0);
    if fill_w > 1.0 {
        draw.rect()
            .x_y(-bar_w * 0.5 + fill_w * 0.5, bar_y)
            .w_h(fill_w, bar_h)
            .color(theme.accent);
    }

    let pct = (frac * 100.0).round() as u32;
    let stats = if t.total_bytes > 0 {
        format!(
            "{} / {} ({pct}%)",
            format_bytes(t.received_bytes),
            format_bytes(t.total_bytes)
        )
    } else {
        "Waiting for manifest...".to_owned()
    };
    draw_text_left(
        draw,
        &stats,
        Vec2::new(-w * 0.5 + 18.0, y - 28.0),
        bar_w,
        22.0,
        14,
        theme.text,
    );

    let peer_line = match &t.peer_address {
        Some(addr) => format!("Peer: {addr}  |  ChaCha20-Poly1305 verified chunks"),
        None => "Encrypted LAN transfer (ChaCha20-Poly1305)".to_owned(),
    };
    draw_text_left(
        draw,
        &peer_line,
        Vec2::new(-w * 0.5 + 18.0, y - 54.0),
        bar_w,
        20.0,
        12,
        theme.text_muted,
    );

    if let Some(err) = &t.error {
        draw_text_left(
            draw,
            &format!("Status: {err}"),
            Vec2::new(-w * 0.5 + 18.0, y - 78.0),
            bar_w,
            20.0,
            12,
            theme.warning,
        );
    }

    // Action buttons
    y -= 142.0;
    if t.can_resume {
        draw_button(
            draw,
            theme,
            Vec2::new(0.0, y),
            w,
            48.0,
            "Resume Transfer",
            Some(IconId::Sync),
            true,
            ui,
            UiAction::ResumeTransfer,
        );
        y -= 60.0;
    }
    draw_button(
        draw,
        theme,
        Vec2::new(0.0, y),
        w,
        46.0,
        "Cancel Transfer",
        Some(IconId::Close),
        false,
        ui,
        UiAction::CancelTransfer,
    );
}

fn draw_handoff_result(
    draw: &Draw,
    theme: &ThemeTokens,
    core: &CompanionCore,
    ui: &mut CompanionUiState,
    w: f32,
    top_y: f32,
) {
    let t = core.transfer();
    let mut y = top_y - 26.0;
    draw_text_left(
        draw,
        "Hand-off Result",
        Vec2::new(-w * 0.5, y),
        w,
        28.0,
        22,
        theme.text,
    );

    let (hero_icon, hero_color, headline) = match t.phase {
        TransferPhase::Completed => (IconId::Ok, theme.success, "Import Confirmed"),
        TransferPhase::ReadyToForward => (IconId::Ok, theme.accent, "Bundle Verified"),
        TransferPhase::Forwarding => (IconId::Send, theme.accent, "Sending to Game..."),
        TransferPhase::AwaitingConfirm => (IconId::Warn, theme.warning, "Confirm Game Import"),
        TransferPhase::Failed => (IconId::Error, theme.danger, "Transfer Failed"),
        _ => (IconId::Info, theme.text_muted, "No Recent Hand-off"),
    };

    y -= 126.0;
    let card_h = 204.0;
    draw_card(draw, Vec2::new(0.0, y), w, card_h, theme.surface, theme.border);
    draw_icon(draw, hero_icon, Vec2::new(0.0, y + 66.0), 34.0, hero_color);
    draw_text_center(
        draw,
        headline,
        Vec2::new(0.0, y + 30.0),
        w - 32.0,
        24.0,
        18,
        theme.text,
    );
    draw_text_center(
        draw,
        &t.result_detail,
        Vec2::new(0.0, y - 6.0),
        w - 36.0,
        42.0,
        13,
        theme.text_muted,
    );

    let game_name = t
        .game_display_name
        .as_deref()
        .or(t.game_id.as_deref())
        .unwrap_or("-");
    let bundle_name = t.bundle_name.as_deref().unwrap_or("-");
    let pkg = t.package_id.as_deref().unwrap_or("-");
    let sha_short: String = t
        .sha256
        .as_deref()
        .map(|s| s.chars().take(16).collect())
        .unwrap_or_else(|| "-".to_owned());
    let summary =
        format!("Game: {game_name}  |  Bundle: {bundle_name}\nPackage: {pkg}  |  SHA-256: {sha_short}");
    draw_text_center(
        draw,
        &summary,
        Vec2::new(0.0, y - 60.0),
        w - 32.0,
        38.0,
        11,
        theme.text_muted,
    );

    y -= 136.0;
    if core.pending_bundle().is_some() {
        let forward_icon = if cfg!(target_os = "ios") {
            IconId::Share
        } else {
            IconId::Import
        };
        if t.phase == TransferPhase::ReadyToForward || t.phase == TransferPhase::Failed {
            draw_button(
                draw,
                theme,
                Vec2::new(0.0, y),
                w,
                48.0,
                core.forward_action_label(),
                Some(forward_icon),
                true,
                ui,
                UiAction::ForwardBundle,
            );
            y -= 58.0;
        }
        if t.phase == TransferPhase::AwaitingConfirm {
            draw_button(
                draw,
                theme,
                Vec2::new(0.0, y),
                w,
                48.0,
                "Confirm Import & Delete Copy",
                Some(IconId::Check),
                true,
                ui,
                UiAction::ConfirmImport,
            );
            y -= 58.0;
            draw_button(
                draw,
                theme,
                Vec2::new(0.0, y),
                w,
                42.0,
                "Send Again",
                Some(IconId::Refresh),
                false,
                ui,
                UiAction::ForwardBundle,
            );
            y -= 52.0;
        }
    }

    draw_button(
        draw,
        theme,
        Vec2::new(0.0, y),
        w,
        44.0,
        "Back to Home",
        Some(IconId::Home),
        core.pending_bundle().is_none(),
        ui,
        UiAction::DoneToHome,
    );
}

fn draw_settings_overview(
    draw: &Draw,
    theme: &ThemeTokens,
    core: &CompanionCore,
    ui: &mut CompanionUiState,
    w: f32,
    top_y: f32,
) {
    let mut y = top_y - 26.0;
    draw_text_left(draw, "Settings", Vec2::new(-w * 0.5, y), w, 28.0, 24, theme.text);

    // Storage card
    let storage = core.storage_summary();
    y -= 86.0;
    let storage_h = 124.0;
    draw_card(draw, Vec2::new(0.0, y), w, storage_h, theme.surface, theme.border);
    draw_icon(
        draw,
        IconId::Phone,
        Vec2::new(-w * 0.5 + 26.0, y + 36.0),
        20.0,
        theme.accent,
    );
    draw_text_left(
        draw,
        "Storage Used",
        Vec2::new(-w * 0.5 + 50.0, y + 36.0),
        w - 72.0,
        22.0,
        16,
        theme.text,
    );
    let storage_detail = format!(
        "Staged: {}  |  Partial resume: {}  |  {} file(s)",
        format_bytes(storage.staged_bytes),
        format_bytes(storage.partial_bytes),
        storage.file_count
    );
    draw_text_left(
        draw,
        &storage_detail,
        Vec2::new(-w * 0.5 + 18.0, y + 6.0),
        w - 36.0,
        22.0,
        12,
        theme.text_muted,
    );
    draw_button(
        draw,
        theme,
        Vec2::new(0.0, y - 34.0),
        w - 32.0,
        36.0,
        "Clear Cache",
        Some(IconId::Trash),
        false,
        ui,
        UiAction::ClearCache,
    );

    // Privacy card
    y -= 120.0;
    let priv_h = 92.0;
    draw_card(draw, Vec2::new(0.0, y), w, priv_h, theme.surface, theme.border);
    draw_icon(
        draw,
        IconId::Lock,
        Vec2::new(-w * 0.5 + 26.0, y + 20.0),
        20.0,
        theme.success,
    );
    draw_text_left(
        draw,
        "Privacy: Zero Data Collected",
        Vec2::new(-w * 0.5 + 50.0, y + 20.0),
        w - 72.0,
        22.0,
        15,
        theme.text,
    );
    draw_text_left(
        draw,
        "Transfers run directly over your local Wi-Fi. No analytics, accounts, or uploads. Bundles are deleted after import.",
        Vec2::new(-w * 0.5 + 18.0, y - 16.0),
        w - 36.0,
        38.0,
        12,
        theme.text_muted,
    );

    // About / Licences link card
    y -= 86.0;
    let about_h = 56.0;
    let about_c = Vec2::new(0.0, y);
    draw_card(draw, about_c, w, about_h, theme.surface, theme.border);
    draw_icon(
        draw,
        IconId::Info,
        Vec2::new(-w * 0.5 + 26.0, y),
        20.0,
        theme.accent,
    );
    draw_text_left(
        draw,
        "About & Licences",
        Vec2::new(-w * 0.5 + 50.0, y + 8.0),
        w - 92.0,
        20.0,
        15,
        theme.text,
    );
    draw_text_left(
        draw,
        &format!("{PUBLISHER}  |  v{APP_VERSION}"),
        Vec2::new(-w * 0.5 + 50.0, y - 10.0),
        w - 92.0,
        18.0,
        12,
        theme.text_muted,
    );
    draw_icon(
        draw,
        IconId::ChevronRight,
        Vec2::new(w * 0.5 - 22.0, y),
        16.0,
        theme.text_muted,
    );
    ui.hits.push(HitRect::from_center(
        about_c,
        w,
        about_h,
        UiAction::OpenAboutLicences,
    ));

    if let Some(banner) = core.status_banner() {
        y -= 54.0;
        draw_card(draw, Vec2::new(0.0, y), w, 34.0, theme.surface_alt, theme.border);
        draw_text_left(
            draw,
            banner,
            Vec2::new(-w * 0.5 + 14.0, y),
            w - 28.0,
            22.0,
            12,
            theme.text,
        );
    }
}

fn draw_settings_about(draw: &Draw, theme: &ThemeTokens, ui: &mut CompanionUiState, w: f32, top_y: f32) {
    let mut y = top_y - 24.0;
    let back_c = Vec2::new(-w * 0.5 + 48.0, y);
    draw_button(
        draw,
        theme,
        back_c,
        96.0,
        34.0,
        "Back",
        Some(IconId::ArrowLeft),
        false,
        ui,
        UiAction::NavSettings,
    );
    draw_text_left(
        draw,
        "About & Licences",
        Vec2::new(-w * 0.5 + 110.0, y),
        w - 110.0,
        28.0,
        20,
        theme.text,
    );

    let house_count = ICON_INVENTORY
        .iter()
        .filter(|r| r.licence == LICENCE_HOUSE)
        .count();
    let editor_count = ICON_INVENTORY
        .iter()
        .filter(|r| r.licence == LICENCE_EDITOR)
        .count();

    y -= 92.0;
    draw_card(draw, Vec2::new(0.0, y), w, 124.0, theme.surface, theme.border);
    let info_text = format!(
        "{APP_NAME} v{APP_VERSION}\nPackage ID: {APP_ID}\nPublisher: {PUBLISHER}\nEngine: Regia Engine (MPL-2.0)"
    );
    draw_text_left(
        draw,
        &info_text,
        Vec2::new(-w * 0.5 + 16.0, y),
        w - 32.0,
        104.0,
        13,
        theme.text,
    );

    y -= 136.0;
    draw_card(draw, Vec2::new(0.0, y), w, 130.0, theme.surface, theme.border);
    let icons_text = format!(
        "Bundled Icon Sets (unmodified, verified SHA-256):\n- House icons ({house_count} SVGs): {LICENCE_HOUSE} (not granted to third parties)\n- Editor line icons ({editor_count} SVGs): {LICENCE_EDITOR}\nFull SHA-256 table ships in assets/icons/LICENCES.md and store notices."
    );
    draw_text_left(
        draw,
        &icons_text,
        Vec2::new(-w * 0.5 + 16.0, y),
        w - 32.0,
        110.0,
        12,
        theme.text_muted,
    );
}

fn draw_bottom_nav(
    draw: &Draw,
    theme: &ThemeTokens,
    active: Screen,
    ui: &mut CompanionUiState,
    win_w: f32,
    bottom_y: f32,
    nav_h: f32,
) {
    let nav_y = bottom_y + nav_h * 0.5;
    draw_card(
        draw,
        Vec2::new(0.0, nav_y),
        win_w,
        nav_h,
        theme.surface,
        theme.border,
    );
    let half = (win_w * 0.5).min(240.0);
    let home_c = Vec2::new(-half * 0.5, nav_y);
    let settings_c = Vec2::new(half * 0.5, nav_y);

    let home_color = if active == Screen::Home {
        theme.accent
    } else {
        theme.text_muted
    };
    let settings_color = if active == Screen::Settings {
        theme.accent
    } else {
        theme.text_muted
    };

    draw_icon(
        draw,
        IconId::Home,
        Vec2::new(home_c.x, nav_y + 10.0),
        20.0,
        home_color,
    );
    draw_text_center(
        draw,
        "Home",
        Vec2::new(home_c.x, nav_y - 14.0),
        half,
        18.0,
        12,
        home_color,
    );
    ui.hits
        .push(HitRect::from_center(home_c, half, nav_h, UiAction::NavHome));

    draw_icon(
        draw,
        IconId::Settings,
        Vec2::new(settings_c.x, nav_y + 10.0),
        20.0,
        settings_color,
    );
    draw_text_center(
        draw,
        "Settings",
        Vec2::new(settings_c.x, nav_y - 14.0),
        half,
        18.0,
        12,
        settings_color,
    );
    ui.hits.push(HitRect::from_center(
        settings_c,
        half,
        nav_h,
        UiAction::NavSettings,
    ));
}

fn draw_card(draw: &Draw, center: Vec2, w: f32, h: f32, fill: Color, border: Color) {
    draw.rect()
        .xy(center)
        .w_h(w, h)
        .color(fill)
        .stroke(border)
        .stroke_weight(1.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    draw: &Draw,
    theme: &ThemeTokens,
    center: Vec2,
    w: f32,
    h: f32,
    label: &str,
    icon: Option<IconId>,
    primary: bool,
    ui: &mut CompanionUiState,
    action: UiAction,
) {
    let (fill, border, fg) = if primary {
        (theme.accent, theme.accent, theme.on_accent)
    } else {
        (theme.surface_alt, theme.border, theme.text)
    };
    draw_card(draw, center, w, h, fill, border);
    if let Some(icon_id) = icon {
        draw_icon(
            draw,
            icon_id,
            Vec2::new(center.x - w * 0.5 + 24.0, center.y),
            18.0,
            fg,
        );
    }
    draw_text_center(draw, label, center, w - 48.0, h, 14, fg);
    ui.hits.push(HitRect::from_center(center, w, h, action));
}

fn draw_text_left(draw: &Draw, text: &str, left_mid: Vec2, w: f32, h: f32, size: u32, color: Color) {
    draw.text(text)
        .font_size(size)
        .left_justify()
        .align_text_middle_y()
        .x_y(left_mid.x + w * 0.5, left_mid.y)
        .w_h(w, h)
        .color(color);
}

fn draw_text_center(draw: &Draw, text: &str, center: Vec2, w: f32, h: f32, size: u32, color: Color) {
    draw.text(text)
        .font_size(size)
        .center_justify()
        .align_text_middle_y()
        .xy(center)
        .w_h(w, h)
        .color(color);
}
