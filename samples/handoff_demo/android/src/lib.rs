// SPDX-License-Identifier: MIT-0
//! Android sample for companion handoff (spec 146 § 9, ADR-16558).
//!
//! Embeds [`regia_handoff::EmbeddableReceiver`] in an ECS resource so LAN transfers and
//! `IMPORT_BUNDLE` imports survive Android surface pause/resume cycles. Supports:
//! - tapping the screen (or `--es handoff_scan 1`) to launch Google Code Scanner without `CAMERA`
//!   permission;
//! - `--es handoff_uri <uri>` to pull a pairing URI into `files/inbox/`;
//! - `--es handoff_code <64-hex>` for manual typed-key mDNS fallback;
//! - inbound `org.regiaengine.companion.IMPORT_BUNDLE` intents with a `FileProvider` content URI
//!   and `org.regiaengine.companion.EXTRA_MANIFEST`.

use std::time::Instant;

use regia::prelude::*;
use regia::ui::style::{FlexDirection, JustifyContent};
use regia::ui::{BackgroundKind, ScaleMode, WrapMode};
use regia_handoff::{EmbeddableReceiver, ReceiveEvent, ScannerStatus};

const GAME_ID: &str = "sample.game";
const LOG_STEP_BYTES: u64 = 32 * 1024 * 1024;

/// Sample plugin demonstrating embedded Android companion handoff.
pub struct HandoffAndroidDemo;

#[derive(Resource)]
struct HandoffState {
    receiver: EmbeddableReceiver,
    phase: String,
    detail: String,
    received: u64,
    total: u64,
    last_logged_bytes: u64,
    started_at: Option<Instant>,
    paused_count: u32,
    resumed_count: u32,
    last_scanner: ScannerStatus,
    dirty: bool,
}

#[derive(Component)]
struct StatusText;

#[derive(Component)]
struct ProgressFill;

impl Plugin for HandoffAndroidDemo {
    fn build(&self, app: &mut App) {
        app.insert_resource(ClearColor([0.05, 0.08, 0.14, 1.0]))
            .add_systems(Startup, (keep_screen_on, setup_handoff, spawn_hud))
            .add_systems(
                Update,
                (track_lifecycle, handle_touch_scan, poll_handoff, refresh_hud),
            );
    }
}

fn keep_screen_on(mut keep: ResMut<KeepScreenOn>) {
    keep.0 = true;
}

fn setup_handoff(mut commands: Commands) {
    #[cfg(target_os = "android")]
    let mut receiver = match EmbeddableReceiver::for_android(GAME_ID) {
        Ok(receiver) => receiver,
        Err(err) => {
            error!(target: "handoff_android", "for_android failed: {err}");
            EmbeddableReceiver::new(GAME_ID, std::env::temp_dir().join("regia-handoff-inbox"))
        }
    };
    #[cfg(not(target_os = "android"))]
    let receiver = EmbeddableReceiver::new(GAME_ID, std::env::temp_dir().join("regia-handoff-inbox"));

    info!(
        target: "handoff_android",
        "boot game_id={GAME_ID} inbox={}",
        receiver.inbox_dir().display()
    );

    #[cfg(target_os = "android")]
    let (phase, detail, started_at) = init_android_launch(&mut receiver);
    #[cfg(not(target_os = "android"))]
    let (phase, detail, started_at) = (
        "Idle (tap to scan QR or send IMPORT_BUNDLE)".to_string(),
        format!("inbox: {}", receiver.inbox_dir().display()),
        None,
    );

    commands.insert_resource(HandoffState {
        receiver,
        phase,
        detail,
        received: 0,
        total: 0,
        last_logged_bytes: 0,
        started_at,
        paused_count: 0,
        resumed_count: 0,
        last_scanner: ScannerStatus::Idle,
        dirty: true,
    });
}

#[cfg(target_os = "android")]
fn init_android_launch(receiver: &mut EmbeddableReceiver) -> (String, String, Option<Instant>) {
    if let Some(uri) = regia::platform::launch_intent_string_extra("handoff_uri") {
        match receiver.start_uri(&uri) {
            Ok(()) => {
                info!(target: "handoff_android", "started uri receive");
                return (
                    "Receiving LAN bundle".to_string(),
                    "started from handoff_uri launch extra".to_string(),
                    Some(Instant::now()),
                );
            }
            Err(err) => {
                warn!(target: "handoff_android", "start_uri failed: {err}");
                return (
                    format!("Failed: {err}"),
                    "handoff_uri start rejected".to_string(),
                    None,
                );
            }
        }
    }
    if let Some(code) = regia::platform::launch_intent_string_extra("handoff_code") {
        match receiver.start_typed_code(&code) {
            Ok(()) => {
                info!(target: "handoff_android", "started typed code receive");
                return (
                    "Receiving via typed key (mDNS)".to_string(),
                    "resolved over mDNS".to_string(),
                    Some(Instant::now()),
                );
            }
            Err(err) => {
                warn!(target: "handoff_android", "start_typed_code failed: {err}");
                return (
                    format!("Failed: {err}"),
                    "mDNS discovery or key rejected".to_string(),
                    None,
                );
            }
        }
    }
    if regia::platform::launch_intent_string_extra("handoff_scan").as_deref() == Some("1") {
        match receiver.start_qr_scan() {
            Ok(()) => {
                info!(target: "handoff_android", "launched google code scanner");
                return (
                    "Scanning QR (Google Code Scanner)".to_string(),
                    "launched without CAMERA permission".to_string(),
                    None,
                );
            }
            Err(err) => {
                warn!(target: "handoff_android", "start_qr_scan failed: {err}");
                return (
                    format!("Scanner failed: {err}"),
                    format!("inbox: {}", receiver.inbox_dir().display()),
                    None,
                );
            }
        }
    }
    (
        "Idle (tap to scan QR or send IMPORT_BUNDLE)".to_string(),
        format!("inbox: {}", receiver.inbox_dir().display()),
        None,
    )
}

fn spawn_hud(mut commands: Commands) {
    let root = commands
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ScaleWithScreen {
                    reference: [1080.0, 2400.0],
                    match_width: 0.5,
                },
                ..Default::default()
            },
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                direction: FlexDirection::Column,
                justify_content: JustifyContent::Center,
                padding: Edges::all(Dimension::Points(48.0)),
                gap: [Dimension::Points(24.0); 2],
                ..Default::default()
            }),
        ))
        .id();

    let panel = commands
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                padding: Edges::all(Dimension::Points(36.0)),
                gap: [Dimension::Points(20.0); 2],
                ..Default::default()
            }),
            Background {
                kind: BackgroundKind::Color(UiColor([0.05, 0.07, 0.11, 0.88])),
            },
            Border {
                color: UiColor([1.0, 1.0, 1.0, 0.18]),
                widths: [2.0; 4],
                radius: [20.0; 4],
            },
        ))
        .id();
    commands.entity(root).add_child(panel);

    let title = commands
        .spawn((
            UiNode,
            Text {
                spans: vec![TextSpan::lit("Regia Companion Handoff").with_style(TextStyle {
                    font_px: 42.0,
                    color: UiColor([0.92, 0.96, 1.0, 1.0]),
                    bold: true,
                    ..Default::default()
                })],
                wrap: WrapMode::Word,
                ..Default::default()
            },
        ))
        .id();
    commands.entity(panel).add_child(title);

    let track = commands
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Points(24.0)],
                ..Default::default()
            }),
            Background {
                kind: BackgroundKind::Color(UiColor([1.0, 1.0, 1.0, 0.12])),
            },
            Border {
                radius: [12.0; 4],
                ..Default::default()
            },
        ))
        .id();
    commands.entity(panel).add_child(track);

    let fill = commands
        .spawn((
            UiNode,
            ProgressFill,
            NodeStyle::new(Style {
                size: [Dimension::Percent(0.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            Background {
                kind: BackgroundKind::Color(UiColor([0.22, 0.78, 0.52, 1.0])),
            },
            Border {
                radius: [12.0; 4],
                ..Default::default()
            },
        ))
        .id();
    commands.entity(track).add_child(fill);

    let body = commands
        .spawn((
            UiNode,
            StatusText,
            Text {
                spans: vec![TextSpan::lit("Starting...").with_style(TextStyle {
                    font_px: 28.0,
                    color: UiColor([0.82, 0.88, 0.94, 1.0]),
                    ..Default::default()
                })],
                wrap: WrapMode::Word,
                ..Default::default()
            },
        ))
        .id();
    commands.entity(panel).add_child(body);
}

fn track_lifecycle(mut events: MessageReader<LifecycleEvent>, mut state: Option<ResMut<HandoffState>>) {
    let Some(state) = state.as_mut() else {
        return;
    };
    for event in events.read() {
        match event {
            LifecycleEvent::Suspended => {
                state.paused_count = state.paused_count.saturating_add(1);
                state.dirty = true;
                info!(
                    target: "handoff_android",
                    "lifecycle suspended count={} running={}",
                    state.paused_count,
                    state.receiver.is_running()
                );
            }
            LifecycleEvent::Resumed => {
                state.resumed_count = state.resumed_count.saturating_add(1);
                state.dirty = true;
                info!(
                    target: "handoff_android",
                    "lifecycle resumed count={} running={}",
                    state.resumed_count,
                    state.receiver.is_running()
                );
            }
            _ => {}
        }
    }
}

fn handle_touch_scan(mut touches: MessageReader<TouchInput>, mut state: Option<ResMut<HandoffState>>) {
    let Some(state) = state.as_mut() else {
        return;
    };
    for touch in touches.read() {
        if touch.phase == TouchPhase::Started && !state.receiver.is_running() {
            match state.receiver.start_qr_scan() {
                Ok(()) => {
                    state.phase = "Scanning QR (Google Code Scanner)".to_string();
                    state.detail = "no CAMERA permission".to_string();
                    state.dirty = true;
                    info!(target: "handoff_android", "touch launched google code scanner");
                }
                Err(err) => {
                    state.detail = format!("scanner error: {err}");
                    state.dirty = true;
                    warn!(target: "handoff_android", "touch start_qr_scan failed: {err}");
                }
            }
        }
    }
}

fn poll_handoff(mut state: Option<ResMut<HandoffState>>, mut clear: ResMut<ClearColor>) {
    let Some(state) = state.as_mut() else {
        return;
    };
    let snap = state.receiver.scanner_snapshot();
    if snap.state != state.last_scanner {
        state.last_scanner = snap.state;
        state.dirty = true;
        info!(
            target: "handoff_android",
            "scanner state={} error={:?}",
            snap.state.as_str(),
            snap.error
        );
        match snap.state {
            ScannerStatus::Scanning => clear.0 = [0.22, 0.16, 0.04, 1.0],
            ScannerStatus::Cancelled => {
                state.phase = "Scan cancelled".to_string();
                clear.0 = [0.05, 0.08, 0.14, 1.0];
            }
            ScannerStatus::Failed => {
                state.phase = format!("Scanner error: {}", snap.error.as_deref().unwrap_or("unknown"));
                clear.0 = [0.24, 0.05, 0.06, 1.0];
            }
            _ => {}
        }
    }

    for event in state.receiver.poll() {
        state.dirty = true;
        match event {
            ReceiveEvent::Connecting { address } => {
                if state.started_at.is_none() {
                    state.started_at = Some(Instant::now());
                }
                state.phase = "Connecting".to_string();
                state.detail = format!("peer {address}");
                clear.0 = [0.04, 0.13, 0.22, 1.0];
                info!(target: "handoff_android", "connecting address={address}");
            }
            ReceiveEvent::Progress { received, total } => {
                if state.started_at.is_none() {
                    state.started_at = Some(Instant::now());
                }
                state.received = received;
                state.total = total;
                let elapsed = state.started_at.map_or(0.0, |t| t.elapsed().as_secs_f64());
                let mib = received as f64 / (1024.0 * 1024.0);
                let total_mib = total as f64 / (1024.0 * 1024.0);
                let rate = if elapsed > 0.05 { mib / elapsed } else { 0.0 };
                state.phase = format!("Receiving {mib:.1} / {total_mib:.1} MiB ({rate:.1} MiB/s)");
                state.detail = format!("elapsed {elapsed:.1}s");
                clear.0 = [0.03, 0.15, 0.24, 1.0];
                if received == total || received.saturating_sub(state.last_logged_bytes) >= LOG_STEP_BYTES {
                    state.last_logged_bytes = received;
                    info!(
                        target: "handoff_android",
                        "progress received={received} total={total} elapsed_s={elapsed:.2} rate_mib_s={rate:.2}"
                    );
                }
            }
            ReceiveEvent::Verified { path, manifest } => {
                let elapsed = state.started_at.take().map_or(0.0, |t| t.elapsed().as_secs_f64());
                state.received = manifest.size;
                state.total = manifest.size;
                let mib = manifest.size as f64 / (1024.0 * 1024.0);
                let rate = if elapsed > 0.001 { mib / elapsed } else { 0.0 };
                state.phase = format!("Verified {} ({mib:.1} MiB)", manifest.name);
                state.detail = format!(
                    "sha256 OK in {elapsed:.2}s ({rate:.1} MiB/s)\npath: {}",
                    path.display()
                );
                clear.0 = [0.04, 0.22, 0.11, 1.0];
                info!(
                    target: "handoff_android",
                    "verified path={} name={} size={} sha256={} elapsed_s={elapsed:.2} rate_mib_s={rate:.2}",
                    path.display(),
                    manifest.name,
                    manifest.size,
                    manifest.sha256
                );
            }
            ReceiveEvent::Failed { reason } => {
                state.started_at = None;
                state.phase = format!("Failed: {reason}");
                state.detail = "transfer or import refused/stopped".to_string();
                clear.0 = [0.26, 0.05, 0.07, 1.0];
                warn!(target: "handoff_android", "failed reason={reason}");
            }
        }
    }
}

fn refresh_hud(
    mut state: Option<ResMut<HandoffState>>,
    mut texts: Query<&mut Text, With<StatusText>>,
    mut fills: Query<&mut NodeStyle, With<ProgressFill>>,
) {
    let Some(state) = state.as_mut() else {
        return;
    };
    if !state.dirty {
        return;
    }
    state.dirty = false;

    let pct = if state.total > 0 {
        ((state.received as f64 / state.total as f64) * 100.0).clamp(0.0, 100.0) as f32
    } else {
        0.0
    };
    for mut fill in &mut fills {
        fill.0.size[0] = Dimension::Percent(pct);
    }

    let entries = state.receiver.inbox_entries();
    let inbox_summary = if entries.is_empty() {
        "(empty)".to_string()
    } else {
        entries
            .iter()
            .map(|e| format!("{} ({} B)", e.name, e.size))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let body = format!(
        "Phase: {}\n{}\nScanner: {}\nLifecycle: pauses={} resumes={}\nInbox ({}): {}",
        state.phase,
        state.detail,
        state.last_scanner.as_str(),
        state.paused_count,
        state.resumed_count,
        state.receiver.inbox_dir().display(),
        inbox_summary
    );

    for mut text in &mut texts {
        text.spans = vec![TextSpan::lit(body.clone()).with_style(TextStyle {
            font_px: 26.0,
            color: UiColor([0.85, 0.91, 0.96, 1.0]),
            ..Default::default()
        })];
    }
}

regia::android_main!(HandoffAndroidDemo);
