// SPDX-License-Identifier: MPL-2.0
//! Following people over time and choosing the performer.
//!
//! When every listed person carries the source's own id, those ids are the tracks. Otherwise each
//! frame's people are matched to the tracks so far: a track predicts its points at constant
//! velocity, and the closest pairs (mean point distance over the person's size) are joined first,
//! as long as they are close enough. A track that is not seen for a while ends.

use std::collections::BTreeMap;

use super::MocapError;
use super::source::{KEYPOINTS, PersonKeypoints, PoseFrame};

/// The farthest mean point distance, in person sizes, at which a person continues a track. It
/// widens with the time since the track was last seen.
const GATE: f64 = 0.18;
/// How long a track waits for its person to come back, seconds.
const PATIENCE: f64 = 1.0;
/// Points two observations must share to be compared.
const MIN_SHARED: usize = 4;

/// Which person of the video becomes the clip.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PersonChoice {
    /// The one with the largest image over the whole video, weighted by confidence.
    #[default]
    Largest,
    /// By position in the report's list of people, 0 first.
    Index(usize),
    /// The one closest to a pixel at a time in seconds.
    Near {
        /// Seconds from the start.
        time: f64,
        /// Pixels from the left edge.
        x: f64,
        /// Pixels from the top edge.
        y: f64,
    },
}

/// One person followed through the video.
#[derive(Clone, Debug, PartialEq)]
pub struct PersonTrack {
    /// The source's id, when it gave one.
    pub id: Option<u32>,
    /// Per frame, the index of this person in the frame's list.
    pub at: Vec<Option<usize>>,
    /// How many frames show this person.
    pub seen: usize,
    /// Sum over frames of box area times mean confidence.
    pub weight: f64,
}

struct Live {
    track: usize,
    points: [Option<[f64; 2]>; KEYPOINTS],
    velocity: [f64; 2],
    size: f64,
    time: f64,
}

/// Follows every person through `frames`. Tracks are sorted by weight, largest first.
#[must_use]
pub fn follow_people(frames: &[PoseFrame], min_confidence: f64) -> Vec<PersonTrack> {
    let _span = tracing::info_span!("mocap_follow_people", frames = frames.len()).entered();
    let visible = |p: &PersonKeypoints| p.points.iter().filter(|k| k.confidence >= min_confidence).count();
    let people = || frames.iter().flat_map(|f| &f.people);
    let mut tracks: Vec<PersonTrack> = Vec::new();
    let new_track = |id| PersonTrack {
        id,
        at: vec![None; frames.len()],
        seen: 0,
        weight: 0.0,
    };
    if people().next().is_some() && people().all(|p| p.id.is_some()) {
        let mut by_id: BTreeMap<u32, usize> = BTreeMap::new();
        for (f, frame) in frames.iter().enumerate() {
            for (i, person) in frame.people.iter().enumerate() {
                let Some(id) = person.id else { continue };
                let t = *by_id.entry(id).or_insert_with(|| {
                    tracks.push(new_track(Some(id)));
                    tracks.len() - 1
                });
                tracks[t].at[f] = Some(i);
            }
        }
    } else {
        let mut live: Vec<Live> = Vec::new();
        for (f, frame) in frames.iter().enumerate() {
            live.retain(|l| frame.time - l.time <= PATIENCE);
            let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
            for (i, person) in frame.people.iter().enumerate() {
                for (k, l) in live.iter().enumerate() {
                    if let Some(d) = distance(l, person, frame.time, min_confidence) {
                        pairs.push((d, k, i));
                    }
                }
            }
            pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let mut used_live = vec![false; live.len()];
            let mut used_people = vec![false; frame.people.len()];
            for (_, k, i) in pairs {
                if used_live[k] || used_people[i] {
                    continue;
                }
                (used_live[k], used_people[i]) = (true, true);
                tracks[live[k].track].at[f] = Some(i);
                live[k].see(&frame.people[i], frame.time, min_confidence);
            }
            for (i, person) in frame.people.iter().enumerate() {
                if used_people[i] || visible(person) < MIN_SHARED {
                    continue;
                }
                let mut track = new_track(None);
                track.at[f] = Some(i);
                tracks.push(track);
                live.push(Live::new(tracks.len() - 1, person, frame.time, min_confidence));
            }
        }
    }
    for track in &mut tracks {
        for (frame, at) in frames.iter().zip(&track.at) {
            let Some(person) = at.and_then(|i| frame.people.get(i)) else {
                continue;
            };
            track.seen += 1;
            if let Some([l, t, r, b]) = person.bounds(min_confidence) {
                track.weight += (r - l) * (b - t) * person.mean_confidence();
            }
        }
    }
    tracks.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    tracks
}

/// Picks the performer.
///
/// # Errors
///
/// [`MocapError::Empty`] without any person, [`MocapError::Person`] when the choice names nobody.
pub fn choose_person(
    frames: &[PoseFrame],
    tracks: &[PersonTrack],
    choice: PersonChoice,
    min_confidence: f64,
) -> Result<usize, MocapError> {
    if tracks.is_empty() {
        return Err(MocapError::Empty("no person was found in any frame".into()));
    }
    match choice {
        PersonChoice::Largest => Ok(0),
        PersonChoice::Index(i) if i < tracks.len() => Ok(i),
        PersonChoice::Index(i) => Err(MocapError::Person(format!(
            "person {i} does not exist; {} were found",
            tracks.len()
        ))),
        PersonChoice::Near { time, x, y } => {
            let frame = (0..frames.len())
                .min_by(|&a, &b| {
                    let off = |i: usize| (frames[i].time - time).abs();
                    off(a).total_cmp(&off(b))
                })
                .unwrap_or(0);
            let reach = |t: &PersonTrack| {
                let [l, top, r, b] = frames[frame].people.get(t.at[frame]?)?.bounds(min_confidence)?;
                Some(((l + r) * 0.5 - x).hypot((top + b) * 0.5 - y))
            };
            tracks
                .iter()
                .enumerate()
                .filter_map(|(i, t)| reach(t).map(|d| (i, d)))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
                .ok_or_else(|| MocapError::Person(format!("nobody is visible at {time} s")))
        }
    }
}

impl Live {
    fn new(track: usize, person: &PersonKeypoints, time: f64, min_confidence: f64) -> Self {
        let mut live = Self {
            track,
            points: [None; KEYPOINTS],
            velocity: [0.0; 2],
            size: 1.0,
            time,
        };
        live.see(person, time, min_confidence);
        live
    }

    fn see(&mut self, person: &PersonKeypoints, time: f64, min_confidence: f64) {
        let dt = time - self.time;
        let (mut moved, mut count) = ([0.0; 2], 0.0);
        for (old, p) in self.points.iter_mut().zip(&person.points) {
            if p.confidence < min_confidence {
                continue;
            }
            if let Some(o) = old {
                moved = [moved[0] + p.x - o[0], moved[1] + p.y - o[1]];
                count += 1.0;
            }
            *old = Some([p.x, p.y]);
        }
        if count > 0.0 && dt > 0.0 {
            // Half of the new speed: one frame's jitter must not throw the prediction off.
            for (v, m) in self.velocity.iter_mut().zip(moved) {
                *v += 0.5 * (m / count / dt - *v);
            }
        }
        if let Some([l, t, r, b]) = person.bounds(min_confidence) {
            self.size = (r - l).hypot(b - t).max(1.0);
        }
        self.time = time;
    }
}

/// Mean distance between the predicted and the seen points in person sizes, `None` when the
/// person cannot be this track.
fn distance(live: &Live, person: &PersonKeypoints, time: f64, min_confidence: f64) -> Option<f64> {
    let dt = time - live.time;
    let (mut sum, mut count) = (0.0, 0usize);
    for (old, p) in live.points.iter().zip(&person.points) {
        if let (Some(o), true) = (old, p.confidence >= min_confidence) {
            sum += (o[0] + live.velocity[0] * dt - p.x).hypot(o[1] + live.velocity[1] * dt - p.y);
            count += 1;
        }
    }
    if count < MIN_SHARED {
        return None;
    }
    let d = sum / count as f64 / live.size;
    (d <= GATE * (1.0 + 2.0 * dt)).then_some(d)
}
