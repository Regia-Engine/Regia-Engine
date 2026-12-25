// SPDX-License-Identifier: MPL-2.0
//! Many-unit audio micro on the headless backend: `units` units spread over a battlefield, each
//! with a looping engine emitter, firing a weapon cue and landing an impact cue on a stagger.
//! Times the per-frame cost of the emitter sync, the cue starts and the voice tick.
//!
//! ```text
//! cargo run --release -p regia_audio --example audio_army -- [units] [frames] [fire_period]
//! ```
//!
//! Defaults: 200 units, 240 timed frames, each unit fires every 6 frames (10 shots a second at
//! 60 Hz) and its impact lands 3 frames later. Prints one line with microseconds per frame for
//! each stage and the voice counts at the end. No assertion on time: an observational micro.
//!
//! The line also carries two fingerprints of the audible result: `render_hash` over every
//! rendered output sample and `admit_hash` over each play's outcome (the voice id it got, or
//! none) and the real/virtual counts after every tick. An optimisation that keeps both equal
//! for the same arguments keeps the voice admission order and the mixed output.
//!
//! With `AUDIO_ARMY_PROFILE=1` a span timer is installed as the tracing subscriber and the
//! inclusive time and call count of every `regia_audio` span over the timed frames are printed
//! per frame, slowest first (the timer's own cost inflates the stage times it measures).

use std::time::{Duration, Instant};

use regia_audio::{
    Audio, AudioEmitter, AudioSettings, CueEntry, EmitterFrame, EmitterUpdate, ListenerFrame, SoundAsset,
    SoundClip, SoundCue,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;

const DT: f64 = 1.0 / 60.0;
/// Output frames per 60 Hz tick at the headless backend's 48 kHz.
const RENDER_FRAMES: usize = 800;

/// FNV-1a over 64-bit words: a stable fingerprint, not a secure hash.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }

    fn word(&mut self, word: u64) {
        for byte in word.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01B3);
        }
    }
}

/// Inclusive span timing for the profile mode: every span callsite gets one slot; entering a span
/// stamps the time on a per-thread stack and exiting it adds the elapsed time to its slot.
mod profile {
    use std::cell::RefCell;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    /// Per-callsite totals, indexed by span id minus one.
    struct Slots {
        sites: Vec<&'static Metadata<'static>>,
        time: Vec<Duration>,
        calls: Vec<u64>,
    }

    static SLOTS: Mutex<Slots> = Mutex::new(Slots {
        sites: Vec::new(),
        time: Vec::new(),
        calls: Vec::new(),
    });
    /// Time is recorded only while armed (the timed frames).
    pub static ARMED: AtomicBool = AtomicBool::new(false);

    thread_local! {
        #[cfg_attr(
            target_os = "android",
            expect(
                clippy::missing_const_for_thread_local,
                reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
            )
        )]
        static STACK: RefCell<Vec<(u64, Instant)>> = const { RefCell::new(Vec::new()) };
    }

    /// The subscriber: span ids name callsites, not span instances, so creating a span allocates
    /// nothing after its callsite's first use.
    pub struct SpanTimer;

    impl Subscriber for SpanTimer {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.is_span()
        }

        fn new_span(&self, span: &Attributes<'_>) -> Id {
            let site = span.metadata();
            let mut slots = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let slot = match slots.sites.iter().position(|known| std::ptr::eq(*known, site)) {
                Some(slot) => slot,
                None => {
                    slots.sites.push(site);
                    slots.time.push(Duration::ZERO);
                    slots.calls.push(0);
                    slots.sites.len() - 1
                }
            };
            Id::from_u64(slot as u64 + 1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, _event: &Event<'_>) {}

        fn enter(&self, span: &Id) {
            STACK.with(|stack| stack.borrow_mut().push((span.into_u64(), Instant::now())));
        }

        fn exit(&self, span: &Id) {
            let Some((id, start)) = STACK.with(|stack| stack.borrow_mut().pop()) else {
                return;
            };
            if id != span.into_u64() || !ARMED.load(Ordering::Relaxed) {
                return;
            }
            let elapsed = start.elapsed();
            let mut slots = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let slot = (id - 1) as usize;
            if slot < slots.time.len() {
                slots.time[slot] += elapsed;
                slots.calls[slot] += 1;
            }
        }
    }

    /// Prints every span that ran while armed: microseconds and calls per frame, slowest first.
    pub fn report(frames: u64) {
        let slots = SLOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows: Vec<(usize, Duration)> = slots.time.iter().copied().enumerate().collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));
        for (slot, time) in rows {
            if slots.calls[slot] == 0 {
                continue;
            }
            println!(
                "  span {:<32} {:>9.2} us/frame {:>8.1} calls/frame {:>7.3} us/call",
                slots.sites[slot].name(),
                time.as_secs_f64() * 1e6 / frames as f64,
                slots.calls[slot] as f64 / frames as f64,
                time.as_secs_f64() * 1e6 / slots.calls[slot] as f64,
            );
        }
    }
}

fn clip(len: usize, level: f32) -> Result<SoundAsset, String> {
    // A short decaying buzz: content does not matter to the cost, only its length does.
    let samples: Vec<f32> = (0..len)
        .map(|i| level * (1.0 - i as f32 / len as f32) * if i % 64 < 32 { 1.0 } else { -1.0 })
        .collect();
    let clip = SoundClip::new(samples, 48_000).map_err(|error| error.to_string())?;
    Ok(SoundAsset::from_clip(&clip))
}

fn cue(name: &str, variants: &[SoundAsset]) -> SoundCue {
    let mut cue = SoundCue::new(
        name,
        variants
            .iter()
            .map(|asset| CueEntry {
                asset: asset.clone(),
                weight: 1.0,
            })
            .collect(),
    );
    cue.pitch_range = (0.95, 1.05);
    cue.volume_range_db = (-2.0, 0.0);
    cue.bus = Some("World".into());
    cue
}

/// Unit `i`'s position: rings around the listener from 15 m out to roughly 15 + units m.
fn unit_position(i: usize, frame: u64) -> Vec3 {
    let ring = (i / 20) as f32;
    let angle = i as f32 * 0.314 + frame as f32 * 0.002;
    let radius = 15.0 + ring * 20.0;
    Vec3::new(radius * angle.cos(), 0.0, radius * angle.sin())
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let units: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(200);
    let frames: u64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(240);
    let period: u64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(6).max(1);
    let profiling = std::env::var_os("AUDIO_ARMY_PROFILE").is_some_and(|v| v == "1");
    if profiling {
        tracing::subscriber::set_global_default(profile::SpanTimer).map_err(|error| error.to_string())?;
    }

    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    audio.set_listener(ListenerFrame::default());
    let engine = clip(48_000, 0.3)?;
    let shots = [clip(9_600, 0.8)?, clip(12_000, 0.8)?, clip(7_200, 0.8)?];
    let hits = [clip(14_400, 0.7)?, clip(16_800, 0.7)?];
    audio.register_cue(cue("weapon", &shots));
    audio.register_cue(cue("impact", &hits));

    let engine_emitter = AudioEmitter {
        autoplay: false,
        looping: true,
        max_distance: 120.0,
        bus: Some("World".into()),
        ..AudioEmitter::default()
    };
    let weapon_emitter = AudioEmitter {
        autoplay: false,
        looping: false,
        max_distance: 300.0,
        bus: Some("World".into()),
        ..AudioEmitter::default()
    };
    let impact_emitter = AudioEmitter {
        max_distance: 150.0,
        ..weapon_emitter.clone()
    };

    let mut updates = Vec::with_capacity(units);
    for i in 0..units {
        let raw = u32::try_from(i + 1).map_err(|error| error.to_string())?;
        let entity = Entity::from_raw_u32(raw).ok_or("entity id")?;
        audio
            .start_emitter(entity, engine.clone(), &engine_emitter, 0.0)
            .map_err(|error| error.to_string())?;
        updates.push(EmitterUpdate {
            entity,
            emitter: engine_emitter.clone(),
            frame: EmitterFrame {
                position: unit_position(i, 0),
                ..EmitterFrame::default()
            },
        });
    }

    let mut sync = Duration::ZERO;
    let mut starts = Duration::ZERO;
    let mut tick = Duration::ZERO;
    let mut requested = 0u64;
    let mut started = 0u64;
    let mut failed = 0u64;
    let mut first_error = None;
    let mut render_hash = Fnv::new();
    let mut admit_hash = Fnv::new();
    let warm = 60;
    for frame in 0..warm + frames {
        let timed = frame >= warm;
        profile::ARMED.store(timed, std::sync::atomic::Ordering::Relaxed);
        for (i, update) in updates.iter_mut().enumerate() {
            update.frame.position = unit_position(i, frame);
        }
        let t0 = Instant::now();
        audio.sync_emitter_frames(&updates, DT as f32, None, None, None);
        let t1 = Instant::now();
        for i in 0..units {
            let phase = (i as u64 + frame) % period;
            let at = unit_position(i, frame);
            let seed = (i as u64) << 32 | frame;
            let played = if phase == 0 {
                Some(audio.play_cue_seeded_at("weapon", seed, at, &weapon_emitter))
            } else if phase == period / 2 {
                let target = at + Vec3::new(8.0, 0.0, -6.0);
                Some(audio.play_cue_seeded_at("impact", seed, target, &impact_emitter))
            } else {
                None
            };
            if let Some(played) = played {
                admit_hash.word(match &played {
                    Ok(Some(id)) => id.0,
                    Ok(None) => 0,
                    Err(_) => u64::MAX,
                });
                if timed {
                    requested += 1;
                }
                match played {
                    Ok(Some(_)) if timed => started += 1,
                    Err(error) => {
                        failed += 1;
                        first_error.get_or_insert(error.to_string());
                    }
                    _ => {}
                }
            }
        }
        let t2 = Instant::now();
        audio.tick(DT);
        let t3 = Instant::now();
        profile::ARMED.store(false, std::sync::atomic::Ordering::Relaxed);
        admit_hash.word(audio.real_voice_count() as u64);
        admit_hash.word(audio.virtual_voice_count() as u64);
        // The mixer thread's share, untimed: rendering one frame of audio lets finished one-shots
        // leave the backend, as a device stream would, so its sound capacity never fills.
        let rendered = audio
            .render_offline(RENDER_FRAMES)
            .map_err(|error| error.to_string())?;
        for sample in rendered {
            render_hash.word(u64::from(sample.to_bits()));
        }
        if timed {
            sync += t1 - t0;
            starts += t2 - t1;
            tick += t3 - t2;
        }
    }
    let per = |d: Duration| d.as_secs_f64() * 1e6 / frames as f64;
    let stats = audio.voice_budget_stats();
    println!(
        "audio_army units={units} frames={frames} period={period} sync_us={:.1} starts_us={:.1} tick_us={:.1} \
         total_us={:.1} requested/frame={:.1} started/frame={:.1} failed={failed} first_error={first_error:?} real={} virtual={} limit={} \
         render_hash={:016x} admit_hash={:016x} {stats:?}",
        per(sync),
        per(starts),
        per(tick),
        per(sync + starts + tick),
        requested as f64 / frames as f64,
        started as f64 / frames as f64,
        audio.real_voice_count(),
        audio.virtual_voice_count(),
        audio.voice_limit(),
        render_hash.0,
        admit_hash.0,
    );
    if profiling {
        profile::report(frames);
    }
    Ok(())
}
