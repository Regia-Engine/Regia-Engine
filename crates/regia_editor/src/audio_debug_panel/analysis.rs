// SPDX-License-Identifier: MPL-2.0
//! The pure parts of session analysis: the start/stop event diff of two voice lists, the voice
//! filter, and the band spectrum of a block of final-mix samples (an iterative radix-2 FFT with a
//! Hann window).

use regia_audio::VoiceInfo;

/// Lowest band edge of the spectrum, Hz.
pub const SPECTRUM_LOW_HZ: f32 = 20.0;

/// The level a band reads with no signal, dB.
pub const SPECTRUM_FLOOR_DB: f32 = -120.0;

/// Whether an event is a voice starting or ending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// The voice appeared in the voice list (or was live when capture started).
    Start,
    /// The voice left the voice list.
    Stop,
}

impl EventKind {
    /// The name the agent surface reports (`start`, `stop`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }
}

/// One entry of the session event log.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioEvent {
    /// Session seconds of the editor frame that saw the change.
    pub t: f64,
    /// Start or stop.
    pub kind: EventKind,
    /// The voice id.
    pub voice: u64,
    /// The voice's kind name (`regia_audio::voice_kind_name`).
    pub voice_kind: &'static str,
    /// The bus the voice plays on.
    pub bus: String,
    /// The cue that started it, when one did.
    pub cue: Option<String>,
    /// The sound's label.
    pub label: String,
}

impl AudioEvent {
    fn of(t: f64, kind: EventKind, v: &VoiceInfo) -> Self {
        Self {
            t,
            kind,
            voice: v.id.0,
            voice_kind: v.kind,
            bus: v.bus.clone(),
            cue: v.cue.clone(),
            label: v.label.clone(),
        }
    }
}

/// Appends to `out` a `Start` for every voice of `after` missing from `before` and a `Stop` for
/// every voice of `before` missing from `after`, in voice id order. Both lists must be sorted by
/// id; one merge pass, no allocation besides the events.
pub fn diff_voices(t: f64, before: &[VoiceInfo], after: &[VoiceInfo], out: &mut Vec<AudioEvent>) {
    let (mut i, mut j) = (0, 0);
    while i < before.len() || j < after.len() {
        match (before.get(i), after.get(j)) {
            (Some(b), Some(a)) if b.id.0 == a.id.0 => {
                i += 1;
                j += 1;
            }
            (Some(b), Some(a)) if b.id.0 < a.id.0 => {
                out.push(AudioEvent::of(t, EventKind::Stop, b));
                i += 1;
            }
            (Some(_), Some(a)) => {
                out.push(AudioEvent::of(t, EventKind::Start, a));
                j += 1;
            }
            (Some(b), None) => {
                out.push(AudioEvent::of(t, EventKind::Stop, b));
                i += 1;
            }
            (None, Some(a)) => {
                out.push(AudioEvent::of(t, EventKind::Start, a));
                j += 1;
            }
            (None, None) => break,
        }
    }
}

/// True when `filter` selects `voice`: the filter is whitespace-separated terms, and a voice matches
/// when any term appears (ASCII case-insensitive) in its label, bus, cue or kind name. An empty
/// filter matches every voice.
#[must_use]
pub fn matches(filter: &str, voice: &VoiceInfo) -> bool {
    let mut terms = filter.split_whitespace().peekable();
    if terms.peek().is_none() {
        return true;
    }
    let fields = [
        voice.label.as_str(),
        voice.bus.as_str(),
        voice.cue.as_deref().unwrap_or(""),
        voice.kind,
    ];
    terms.any(|term| fields.iter().any(|f| contains_ignore_case(f, term)))
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// In-place iterative radix-2 decimation-in-time FFT (Cooley and Tukey, 1965). `re` and `im` have
/// the same power-of-two length; other lengths are left unchanged.
pub fn fft_in_place(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    if n < 2 || !n.is_power_of_two() || im.len() != n {
        return;
    }
    // Bit-reversal permutation.
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if j > i {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -std::f64::consts::TAU / len as f64;
        let half = len / 2;
        for start in (0..n).step_by(len) {
            for k in 0..half {
                let (s, c) = (angle * k as f64).sin_cos();
                let (wr, wi) = (c as f32, s as f32);
                let (a, b) = (start + k, start + k + half);
                let tr = re[b] * wr - im[b] * wi;
                let ti = re[b] * wi + im[b] * wr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len *= 2;
    }
}

/// One spectrum band: its center frequency (geometric mean of its edges) and level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    /// Center frequency, Hz.
    pub hz: f32,
    /// Peak sine amplitude in the band, dBFS (`SPECTRUM_FLOOR_DB` at silence).
    pub db: f32,
}

/// Reusable buffers of [`band_spectrum`].
#[derive(Debug, Default)]
pub struct SpectrumScratch {
    re: Vec<f32>,
    im: Vec<f32>,
}

/// The `bands` log-spaced band levels of `samples` (power-of-two length) from
/// `SPECTRUM_LOW_HZ` to Nyquist: a Hann window, the FFT, each bin's sine amplitude
/// (`4 |X| / N`, the window's coherent gain undone), and the loudest bin of each band (the nearest
/// bin when a band is narrower than the bin spacing). Writes nothing for an empty or
/// non-power-of-two block.
pub fn band_spectrum(
    samples: &[f32],
    sample_rate: u32,
    bands: usize,
    scratch: &mut SpectrumScratch,
    out: &mut Vec<Band>,
) {
    out.clear();
    let n = samples.len();
    if n < 2 || !n.is_power_of_two() || sample_rate == 0 || bands == 0 {
        return;
    }
    scratch.re.clear();
    scratch.re.extend(samples.iter().enumerate().map(|(i, s)| {
        let w = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos();
        s * w
    }));
    scratch.im.clear();
    scratch.im.resize(n, 0.0);
    fft_in_place(&mut scratch.re, &mut scratch.im);
    let bin_hz = sample_rate as f32 / n as f32;
    let nyquist = sample_rate as f32 / 2.0;
    let half = n / 2;
    let amp = |k: usize| {
        let (r, i) = (scratch.re[k], scratch.im[k]);
        4.0 * (r * r + i * i).sqrt() / n as f32
    };
    let ratio = (nyquist / SPECTRUM_LOW_HZ).max(1.0).powf(1.0 / bands as f32);
    let mut lo = SPECTRUM_LOW_HZ;
    for _ in 0..bands {
        let hi = lo * ratio;
        let first = (lo / bin_hz).ceil() as usize;
        let last = ((hi / bin_hz).ceil() as usize).min(half);
        let peak = if first < last {
            (first..last).map(amp).fold(0.0f32, f32::max)
        } else {
            let center = ((lo * hi).sqrt() / bin_hz).round() as usize;
            amp(center.clamp(1, half.saturating_sub(1).max(1)))
        };
        let db = if peak > 0.0 {
            (20.0 * peak.log10()).max(SPECTRUM_FLOOR_DB)
        } else {
            SPECTRUM_FLOOR_DB
        };
        out.push(Band {
            hz: (lo * hi).sqrt(),
            db,
        });
        lo = hi;
    }
}

/// Peak and RMS of `samples` (0 for an empty block).
#[must_use]
pub fn peak_rms(samples: impl ExactSizeIterator<Item = f32>) -> (f32, f32) {
    let n = samples.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let (peak, sum) = samples.fold((0.0f32, 0.0f64), |(p, s), x| {
        (p.max(x.abs()), s + f64::from(x) * f64::from(x))
    });
    (peak, (sum / n as f64).sqrt() as f32)
}
