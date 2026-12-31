// SPDX-License-Identifier: MPL-2.0
//! Status bar meters (ADR-16180): the editor's repaint rate, its mean frame interval and the
//! process's resident memory, each a quiet label followed by its number in the monospace family,
//! so the digits keep their width while they change.
//!
//! The meters count distinct egui frames (`cumulative_frame_nr`) over windows of at least
//! [`WINDOW_SECONDS`] of input time, so the UI pass running twice in one frame counts once, and an
//! idle editor that repaints only on input shows its real, low repaint rate. Memory is read once
//! per window, not every frame, and the numbers with their units are formatted through the
//! catalog once per window too: a frame between two window closes only reads the kept texts.

use std::sync::Arc;

/// The shortest averaging window, in seconds of egui input time.
pub const WINDOW_SECONDS: f64 = 1.0;

/// One window's figures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    /// Distinct frames per second over the window.
    pub fps: f64,
    /// Mean time between frames over the window, in milliseconds.
    pub frame_ms: f64,
    /// The process's resident set size at the end of the window, when the platform reports it.
    pub memory_bytes: Option<u64>,
}

/// The meters' running state: the start of the open window and the last finished reading.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Meters {
    start: Option<(f64, u64)>,
    reading: Option<Reading>,
}

/// A reading's numbers as drawn, with their units: made when a window closes and kept until the
/// next one, so a frame draws them without formatting.
#[derive(Debug, Clone, Default, PartialEq)]
struct Shown {
    fps: Arc<str>,
    frame: Arc<str>,
    memory: Option<Arc<str>>,
}

impl Shown {
    fn of(reading: Reading) -> Self {
        Self {
            fps: format_fps(reading.fps).into(),
            frame: tr!(
                "ed-status-chrome-frame-value",
                "{ $ms } ms",
                ms = format_ms(reading.frame_ms)
            )
            .into(),
            memory: reading.memory_bytes.map(|bytes| {
                let (value, unit) = format_memory(bytes);
                match unit {
                    MemoryUnit::Megabytes => {
                        tr!("ed-status-chrome-memory-mb", "{ $value } MB", value = value)
                    }
                    MemoryUnit::Gigabytes => {
                        tr!("ed-status-chrome-memory-gb", "{ $value } GB", value = value)
                    }
                }
                .into()
            }),
        }
    }
}

/// The meters' state kept in the egui context between frames.
#[derive(Debug, Clone, Default)]
struct State {
    meters: Meters,
    shown: Option<Shown>,
}

impl Meters {
    /// Notes frame `frame` drawn at input time `now` (seconds). When the open window has lasted
    /// [`WINDOW_SECONDS`] and seen a frame, closes it into a reading, asking `memory` for the
    /// resident size, and opens the next one. Returns whether a new reading was made.
    pub fn sample(&mut self, now: f64, frame: u64, memory: impl FnOnce() -> Option<u64>) -> bool {
        let Some((t0, f0)) = self.start else {
            self.start = Some((now, frame));
            return false;
        };
        // A clock or frame counter that went backwards (a new context): start over.
        if now < t0 || frame < f0 {
            self.start = Some((now, frame));
            return false;
        }
        let elapsed = now - t0;
        let frames = frame - f0;
        if elapsed < WINDOW_SECONDS || frames == 0 {
            return false;
        }
        let frames = frames as f64;
        self.reading = Some(Reading {
            fps: frames / elapsed,
            frame_ms: elapsed * 1000.0 / frames,
            memory_bytes: memory(),
        });
        self.start = Some((now, frame));
        true
    }

    /// The last finished reading, if a window has closed yet.
    #[must_use]
    pub fn reading(&self) -> Option<Reading> {
        self.reading
    }
}

/// `fps` rounded to a whole number.
#[must_use]
pub fn format_fps(fps: f64) -> String {
    format!("{:.0}", fps.max(0.0))
}

/// `ms` with one decimal; the unit comes from the catalog.
#[must_use]
pub fn format_ms(ms: f64) -> String {
    format!("{:.1}", ms.max(0.0))
}

/// The unit [`format_memory`] chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryUnit {
    /// Binary megabytes (MiB), shown as MB.
    Megabytes,
    /// Binary gigabytes (GiB), shown as GB.
    Gigabytes,
}

/// `bytes` as a number and its unit: binary megabytes below one gibibyte, gibibytes with two
/// decimals above. The unit's text comes from the catalog.
#[must_use]
pub fn format_memory(bytes: u64) -> (String, MemoryUnit) {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        (format!("{:.2}", b / GIB), MemoryUnit::Gigabytes)
    } else {
        (format!("{:.0}", b / MIB), MemoryUnit::Megabytes)
    }
}

fn meters_id() -> egui::Id {
    egui::Id::new("status-chrome-meters")
}

/// One meter: a quiet label and a monospace number, with `hint` on hover.
fn meter(ui: &mut egui::Ui, label: &str, value: &str, hint: &str) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = tokens.metrics.spacing_xs;
        // Right-to-left row: the number is added first so it lands right of its label.
        ui.label(egui::RichText::new(value).monospace().color(tokens.text));
        ui.label(egui::RichText::new(label).color(tokens.muted));
    })
    .response
    .on_hover_text(hint);
}

/// Samples the meters for this frame and draws them (repaint rate, frame interval, memory) in a
/// right-to-left status bar layout, the rightmost first. Draws nothing until the first window
/// closes.
pub fn meters(ui: &mut egui::Ui) {
    let _span = tracing::trace_span!("editor.status_meters").entered();
    let ctx = ui.ctx().clone();
    let now = ctx.input(|i| i.time);
    let frame = ctx.cumulative_frame_nr();
    let mut state: State = ctx.data(|d| d.get_temp(meters_id())).unwrap_or_default();
    if state.meters.sample(now, frame, regia_render::process_rss_bytes) || state.shown.is_none() {
        state.shown = state.meters.reading().map(Shown::of);
    }
    let shown = state.shown.clone();
    ctx.data_mut(|d| d.insert_temp(meters_id(), state));
    let Some(shown) = shown else {
        return;
    };
    if let Some(memory) = &shown.memory {
        meter(
            ui,
            &tr!("ed-status-chrome-memory", "Memory"),
            memory,
            &tr!(
                "ed-status-chrome-memory-hint",
                "The editor process's resident memory"
            ),
        );
    }
    meter(
        ui,
        &tr!("ed-status-chrome-frame", "Frame"),
        &shown.frame,
        &tr!(
            "ed-status-chrome-frame-hint",
            "Mean time between editor frames over the last second"
        ),
    );
    meter(
        ui,
        &tr!("ed-status-chrome-fps", "FPS"),
        &shown.fps,
        &tr!(
            "ed-status-chrome-fps-hint",
            "Editor frames drawn per second; an idle editor repaints only on input"
        ),
    );
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_closes_after_a_second_and_counts_distinct_frames() {
        let mut m = Meters::default();
        assert!(!m.sample(10.0, 100, || Some(1)));
        assert!(m.reading().is_none());
        // The second UI pass of the same frame and a short gap do not close the window.
        assert!(!m.sample(10.0, 100, || Some(1)));
        assert!(!m.sample(10.5, 130, || Some(1)));
        assert!(m.sample(11.0, 160, || Some(512 * 1024 * 1024)));
        let r = m.reading().expect("a reading");
        assert!((r.fps - 60.0).abs() < 1e-9);
        assert!((r.frame_ms - 1000.0 / 60.0).abs() < 1e-9);
        assert_eq!(r.memory_bytes, Some(512 * 1024 * 1024));
    }

    #[test]
    fn memory_is_read_only_when_a_window_closes() {
        let mut m = Meters::default();
        let mut reads = 0;
        for i in 0..30_u32 {
            m.sample(f64::from(i) * 0.1, u64::from(i), || {
                reads += 1;
                None
            });
        }
        // Windows close at t = 1.0, 2.0: two reads in 2.9 s of frames.
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_window_without_new_frames_stays_open_and_a_reset_clock_restarts() {
        let mut m = Meters::default();
        m.sample(0.0, 5, || None);
        assert!(!m.sample(3.0, 5, || None));
        assert!(m.sample(4.0, 9, || None));
        assert!((m.reading().expect("reading").fps - 1.0).abs() < 1e-9);
        assert!(!m.sample(1.0, 2, || None));
        assert!(
            m.reading().is_some(),
            "the last reading stays until the next window closes"
        );
    }

    #[test]
    fn numbers_format_with_stable_units() {
        assert_eq!(format_fps(59.6), "60");
        assert_eq!(format_fps(-1.0), "0");
        assert_eq!(format_ms(16.666), "16.7");
        assert_eq!(
            format_memory(800 * 1024 * 1024),
            ("800".to_owned(), MemoryUnit::Megabytes)
        );
        assert_eq!(
            format_memory(3 * 1024 * 1024 * 1024 / 2),
            ("1.50".to_owned(), MemoryUnit::Gigabytes)
        );
    }

    #[test]
    fn shown_texts_carry_their_units_from_the_catalog() {
        let shown = Shown::of(Reading {
            fps: 59.6,
            frame_ms: 16.666,
            memory_bytes: Some(800 * 1024 * 1024),
        });
        assert_eq!(&*shown.fps, "60");
        assert!(shown.frame.contains("16.7") && shown.frame.contains("ms"));
        let memory = shown.memory.expect("memory text");
        assert!(memory.contains("800") && memory.contains("MB"));
        let none = Shown::of(Reading {
            fps: 1.0,
            frame_ms: 1000.0,
            memory_bytes: None,
        });
        assert!(none.memory.is_none());
    }
}
