// SPDX-License-Identifier: MPL-2.0
//! A small deterministic synthesizer for the starter sound effects and music loops: square,
//! triangle, saw, parabolic sine and pitched sample-and-hold noise voices with a linear
//! attack/release envelope, frequency sweeps, vibrato and a one-pole low-pass, mixed and written
//! as 16-bit mono PCM WAV at [`SAMPLE_RATE`].
//!
//! Music is a step sequencer: a tempo in samples per sixteenth note, a chord per bar (bass and
//! arpeggio follow it), a written melody and a drum pattern. Every loop is a whole number of steps
//! and every note ends inside it, so the file loops without a click. Only `+ - * /` and `floor` on
//! `f32` are used, so the output is the same on every platform.

use super::texgen::{hash2, unit};

/// Samples per second of every generated sound.
pub(crate) const SAMPLE_RATE: u32 = 22_050;
const SR: f32 = SAMPLE_RATE as f32;

/// A voice's waveform.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Wave {
    /// Pulse wave with this duty cycle (0.5 = square).
    Pulse(f32),
    /// Triangle.
    Triangle,
    /// Rising saw.
    Saw,
    /// Parabolic sine approximation.
    Sine,
    /// Sample-and-hold noise: a new random level each period of the voice's frequency.
    Noise,
}

/// One voice in a sound: a waveform swept from `f0` to `f1` Hz over `len` seconds from `at`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tone {
    pub(crate) at: f32,
    pub(crate) len: f32,
    pub(crate) f0: f32,
    pub(crate) f1: f32,
    pub(crate) wave: Wave,
    pub(crate) vol: f32,
    pub(crate) attack: f32,
    pub(crate) release: f32,
    /// Vibrato depth as a fraction of the frequency (6 Hz triangle).
    pub(crate) vibrato: f32,
    /// One-pole low-pass coefficient in `(0, 1]`; 1 passes everything.
    pub(crate) lowpass: f32,
}

impl Tone {
    /// A tone with no sweep, a 5 ms attack, a release over its last fifth and no filter.
    pub(crate) fn note(at: f32, len: f32, freq: f32, wave: Wave, vol: f32) -> Self {
        Self {
            at,
            len,
            f0: freq,
            f1: freq,
            wave,
            vol,
            attack: 0.005,
            release: len * 0.2,
            vibrato: 0.0,
            lowpass: 1.0,
        }
    }

    /// A percussive tone: instant attack, linear decay over its whole length.
    pub(crate) fn hit(at: f32, len: f32, f0: f32, f1: f32, wave: Wave, vol: f32) -> Self {
        Self {
            at,
            len,
            f0,
            f1,
            wave,
            vol,
            attack: 0.001,
            release: len,
            vibrato: 0.0,
            lowpass: 1.0,
        }
    }

    /// The same tone with a one-pole low-pass.
    pub(crate) fn filtered(mut self, lowpass: f32) -> Self {
        self.lowpass = lowpass;
        self
    }

    /// The same tone with vibrato.
    pub(crate) fn wobble(mut self, depth: f32) -> Self {
        self.vibrato = depth;
        self
    }
}

fn parabolic_sine(phase: f32) -> f32 {
    // phase in [0, 1): a parabola per half period, within 6 % of a sine.
    let x = phase * 2.0 - 1.0;
    -4.0 * x * (1.0 - x.abs())
}

fn triangle(phase: f32) -> f32 {
    1.0 - 4.0 * (phase - 0.5).abs()
}

/// Mixes `tones` into a buffer of `seconds` (samples past the end are dropped).
pub(crate) fn render(tones: &[Tone], seconds: f32, seed: u32) -> Vec<f32> {
    let total = (seconds * SR).floor() as usize;
    let mut out = vec![0.0f32; total];
    for (k, tone) in tones.iter().enumerate() {
        let start = (tone.at * SR).floor() as usize;
        let len = (tone.len * SR).floor() as usize;
        let mut phase = 0.0f32;
        let mut held = 0.0f32;
        let mut filtered = 0.0f32;
        let mut noise_step = 0i32;
        for i in 0..len {
            let Some(slot) = out.get_mut(start + i) else {
                break;
            };
            let t = i as f32 / SR;
            let frac = i as f32 / len.max(1) as f32;
            let mut freq = tone.f0 + (tone.f1 - tone.f0) * frac;
            if tone.vibrato != 0.0 {
                freq *= 1.0 + tone.vibrato * triangle((t * 6.0) - (t * 6.0).floor());
            }
            let before = phase;
            phase += freq / SR;
            phase -= phase.floor();
            let raw = match tone.wave {
                Wave::Pulse(duty) => {
                    if phase < duty {
                        1.0
                    } else {
                        -1.0
                    }
                }
                Wave::Triangle => triangle(phase),
                Wave::Saw => phase * 2.0 - 1.0,
                Wave::Sine => parabolic_sine(phase),
                Wave::Noise => {
                    if phase < before || i == 0 {
                        noise_step += 1;
                        held = unit(hash2(noise_step, k as i32, seed)) * 2.0 - 1.0;
                    }
                    held
                }
            };
            filtered += tone.lowpass * (raw - filtered);
            let attack = if tone.attack > 0.0 {
                (t / tone.attack).min(1.0)
            } else {
                1.0
            };
            let left = tone.len - t;
            let release = if tone.release > 0.0 {
                (left / tone.release).clamp(0.0, 1.0)
            } else {
                1.0
            };
            *slot += filtered * tone.vol * attack * release;
        }
    }
    out
}

/// 16-bit mono PCM WAV bytes of `samples` (clipped to `[-1, 1]`).
pub(crate) fn wav(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32_000.0).floor() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Equal-tempered ratios of the twelve semitones above a note.
const SEMITONES: [f32; 12] = [
    1.0,
    1.059_463_1,
    1.122_462,
    1.189_207_1,
    1.259_921,
    1.334_839_9,
    std::f32::consts::SQRT_2,
    1.498_307_1,
    1.587_401_1,
    1.681_792_8,
    1.781_797_4,
    1.887_748_6,
];

/// The frequency of MIDI note `n` (60 = middle C, 69 = 440 Hz).
pub(crate) fn midi(n: i32) -> f32 {
    let mut f = 261.625_58 * SEMITONES[n.rem_euclid(12) as usize];
    let mut octave = n.div_euclid(12) - 5;
    while octave > 0 {
        f *= 2.0;
        octave -= 1;
    }
    while octave < 0 {
        f *= 0.5;
        octave += 1;
    }
    f
}

/// Parses a note name such as `C4`, `F#5` or `Bb3` to its MIDI number.
fn note_number(name: &str) -> Option<i32> {
    let mut chars = name.chars();
    let base = match chars.next()? {
        'C' => 0,
        'D' => 2,
        'E' => 4,
        'F' => 5,
        'G' => 7,
        'A' => 9,
        'B' => 11,
        _ => return None,
    };
    let rest: String = chars.collect();
    let (shift, octave) = if let Some(o) = rest.strip_prefix('#') {
        (1, o)
    } else if let Some(o) = rest.strip_prefix('b') {
        (-1, o)
    } else {
        (0, rest.as_str())
    };
    let octave: i32 = octave.parse().ok()?;
    Some((octave + 1) * 12 + base + shift)
}

/// A melody line, one token per step: a note name starts a note, `-` holds the previous note
/// and `.` is silence.
fn melody(line: &str) -> Vec<Option<(i32, usize)>> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut out = vec![None; tokens.len()];
    let mut i = 0;
    while i < tokens.len() {
        if let Some(n) = note_number(tokens[i]) {
            let mut len = 1;
            while tokens.get(i + len) == Some(&"-") {
                len += 1;
            }
            out[i] = Some((n, len));
            i += len;
        } else {
            i += 1;
        }
    }
    out
}

/// A chord: root MIDI note and the semitones of its upper tones.
#[derive(Clone, Copy)]
pub(crate) struct Chord(pub(crate) i32, pub(crate) [i32; 3]);

pub(crate) const MAJOR: [i32; 3] = [0, 4, 7];
pub(crate) const MINOR: [i32; 3] = [0, 3, 7];
pub(crate) const SUS2: [i32; 3] = [0, 2, 7];

/// A looping song: tempo, one chord per bar, a melody, and per-step drum hits.
pub(crate) struct Song<'a> {
    pub(crate) samples_per_step: u32,
    pub(crate) chords: &'a [Chord],
    pub(crate) lead: &'a str,
    pub(crate) lead_wave: Wave,
    /// Drum pattern over 16 steps: `k` kick, `s` snare, `h` hat, `.` nothing.
    pub(crate) drums: &'a str,
    /// Bass rhythm over 16 steps: `x` plays the root, `o` the fifth, `.` rests.
    pub(crate) bass: &'a str,
    /// Arpeggio volume (0 = none) and pattern direction.
    pub(crate) arp_vol: f32,
    pub(crate) pad: bool,
}

/// Renders a song: 16 steps per bar, one bar per chord.
pub(crate) fn render_song(song: &Song<'_>, seed: u32) -> Vec<f32> {
    let step = song.samples_per_step as f32 / SR;
    let steps = song.chords.len() * 16;
    let seconds = steps as f32 * step;
    let mut tones = Vec::new();
    let drums: Vec<char> = song.drums.chars().filter(|c| !c.is_whitespace()).collect();
    let bass: Vec<char> = song.bass.chars().filter(|c| !c.is_whitespace()).collect();
    for (bar, chord) in song.chords.iter().enumerate() {
        let Chord(root, tones3) = *chord;
        for s in 0..16 {
            let at = (bar * 16 + s) as f32 * step;
            match bass.get(s).copied().unwrap_or('.') {
                'x' => tones.push(Tone::note(at, step * 1.8, midi(root - 24), Wave::Triangle, 0.32)),
                'o' => tones.push(Tone::note(
                    at,
                    step * 1.8,
                    midi(root - 24 + 7),
                    Wave::Triangle,
                    0.28,
                )),
                _ => {}
            }
            if song.arp_vol > 0.0 {
                let order = [0usize, 1, 2, 1];
                let n = root + tones3[order[s % 4]] + if s % 8 >= 4 { 12 } else { 0 };
                tones.push(Tone::note(
                    at,
                    step * 0.9,
                    midi(n),
                    Wave::Pulse(0.125),
                    song.arp_vol,
                ));
            }
            match drums.get(s).copied().unwrap_or('.') {
                'k' => tones.push(Tone::hit(at, 0.12, 150.0, 45.0, Wave::Sine, 0.55)),
                's' => {
                    tones.push(Tone::hit(at, 0.14, 3200.0, 2600.0, Wave::Noise, 0.22).filtered(0.6));
                    tones.push(Tone::hit(at, 0.08, 220.0, 160.0, Wave::Triangle, 0.2));
                }
                'h' => tones.push(Tone::hit(at, 0.04, 9000.0, 9000.0, Wave::Noise, 0.08)),
                _ => {}
            }
        }
        if song.pad {
            let at = (bar * 16) as f32 * step;
            for t in tones3 {
                let mut pad = Tone::note(at, step * 15.5, midi(root + t), Wave::Triangle, 0.07);
                pad.attack = step * 3.0;
                pad.release = step * 4.0;
                tones.push(pad.wobble(0.004));
            }
        }
    }
    for (i, note) in melody(song.lead).into_iter().enumerate() {
        if let Some((n, len)) = note {
            let at = i as f32 * step;
            let len = (len as f32 * step * 0.92).min(seconds - at - 0.002);
            tones.push(Tone::note(at, len, midi(n), song.lead_wave, 0.2).wobble(0.006));
        }
    }
    let mut mix = render(&tones, seconds, seed);
    for s in &mut mix {
        *s *= 0.8;
    }
    mix
}

/// Scales a buffer so its peak is `peak` (silence stays silent).
pub(crate) fn normalize(samples: &mut [f32], peak: f32) {
    let max = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if max > 0.0 {
        let k = peak / max;
        for s in samples {
            *s *= k;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_and_midi_agree() {
        assert_eq!(note_number("A4"), Some(69));
        assert_eq!(note_number("C4"), Some(60));
        assert_eq!(note_number("F#5"), Some(78));
        assert_eq!(note_number("Bb3"), Some(58));
        assert!((midi(69) - 440.0).abs() < 0.01);
        assert!((midi(57) - 220.0).abs() < 0.01);
    }

    #[test]
    fn wav_header_matches_its_data() {
        let bytes = wav(&[0.0, 1.0, -1.0]);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]),
            6
        );
        assert_eq!(bytes.len(), 44 + 6);
    }

    #[test]
    fn a_song_loops_on_whole_steps_and_ends_quiet() {
        let song = Song {
            samples_per_step: 2_000,
            chords: &[Chord(60, MAJOR)],
            lead: "C5 - E5 . G5 - - - C6 . . . G5 - E5 -",
            lead_wave: Wave::Pulse(0.25),
            drums: "k...s...k...s...",
            bass: "x...o...x...o...",
            arp_vol: 0.05,
            pad: true,
        };
        let samples = render_song(&song, 1);
        assert_eq!(samples.len(), 16 * 2_000);
        assert!(
            samples.last().is_some_and(|s| s.abs() < 0.05),
            "the loop seam is near silence"
        );
    }
}
