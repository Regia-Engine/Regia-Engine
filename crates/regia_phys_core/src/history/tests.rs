// SPDX-License-Identifier: MPL-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::state::{self, DetReadLimits};

const SPHERE: HitPart = HitPart::new(HitVolume::Sphere { radius: 0.5 }, 1);

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, y, z))
}

fn history(cap: u32) -> HitHistory {
    HitHistory::new(HitHistorySettings {
        capacity_ticks: cap,
        ..HitHistorySettings::default()
    })
    .unwrap()
}

fn ray_z(x: f32, y: f32) -> HitRay {
    HitRay::new(Vec3::new(x, y, 0.0), Vec3::Z, 100.0).unwrap()
}

/// A quarter turn about Y: `(cos 45°, sin 45°)` of the half angle.
fn quarter_turn_y() -> Quaternion {
    let h = core::f32::consts::FRAC_1_SQRT_2;
    Quaternion::new(Vec3::new(0.0, h, 0.0), h)
}

#[test]
fn settings_out_of_range_are_refused() {
    let bad = [
        HitHistorySettings {
            capacity_ticks: 1,
            ..HitHistorySettings::default()
        },
        HitHistorySettings {
            max_entities: 0,
            ..HitHistorySettings::default()
        },
        HitHistorySettings {
            max_parts_per_entity: 257,
            ..HitHistorySettings::default()
        },
    ];
    for s in bad {
        assert_eq!(HitHistory::new(s).unwrap_err().code(), "bad_settings");
    }
}

#[test]
fn window_for_edges() {
    let mut h = history(4);
    assert_eq!(h.window_for(HitTime::at(0)).unwrap_err().code(), "empty");
    for t in 10..16 {
        h.record(
            t,
            &[HitSample {
                id: 1,
                pose: at(t as f32, 0.0, 0.0),
                parts: &[SPHERE],
            }],
        )
        .unwrap();
    }
    assert_eq!(h.ticks().collect::<Vec<_>>(), [12, 13, 14, 15]);
    assert_eq!(
        h.window_for(HitTime::at(11)).unwrap_err(),
        HitHistoryError::TooOld { oldest: 12 }
    );
    assert_eq!(
        h.window_for(HitTime::at(16)).unwrap_err(),
        HitHistoryError::InFuture { newest: 15 }
    );
    let late = HitTime::new(15, 0.25).unwrap();
    assert_eq!(h.window_for(late).unwrap_err().code(), "in_future");
    let w = h.window_for(HitTime::new(13, 0.25).unwrap()).unwrap();
    assert_eq!(w.tick(), 13);
    assert_eq!(w.entity(1).unwrap().0.p.x, 13.25);
    assert!(HitTime::new(3, 1.0).is_none());
    assert!(HitTime::new(3, -0.0).is_some());
    assert!(HitTime::new(3, f32::NAN).is_none());
}

#[test]
fn a_skipped_tick_is_missing_tick() {
    let mut h = history(8);
    for t in [1u64, 2, 4] {
        h.record(
            t,
            &[HitSample {
                id: 1,
                pose: at(0.0, 0.0, 5.0),
                parts: &[SPHERE],
            }],
        )
        .unwrap();
    }
    assert_eq!(
        h.window_for(HitTime::at(3)).unwrap_err(),
        HitHistoryError::MissingTick { tick: 3 }
    );
    assert_eq!(
        h.window_for(HitTime::new(2, 0.5).unwrap()).unwrap_err(),
        HitHistoryError::MissingTick { tick: 3 }
    );
    assert!(h.window_for(HitTime::at(4)).is_ok());
}

#[test]
fn record_refuses_bad_samples_without_changing_anything() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 0.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let before = h.clone();
    let dup = [
        HitSample {
            id: 2,
            pose: at(0.0, 0.0, 0.0),
            parts: &[],
        },
        HitSample {
            id: 2,
            pose: at(1.0, 0.0, 0.0),
            parts: &[],
        },
    ];
    assert_eq!(
        h.record(2, &dup).unwrap_err(),
        HitHistoryError::DuplicateId { id: 2 }
    );
    let nan = [HitSample {
        id: 3,
        pose: at(f32::NAN, 0.0, 0.0),
        parts: &[],
    }];
    assert_eq!(h.record(2, &nan).unwrap_err().code(), "invalid_sample");
    let flat = [HitSample {
        id: 3,
        pose: at(0.0, 0.0, 0.0),
        parts: &[HitPart::new(HitVolume::Sphere { radius: 0.0 }, 0)],
    }];
    assert_eq!(h.record(2, &flat).unwrap_err().code(), "invalid_sample");
    let many = [SPHERE; 17];
    let wide = [HitSample {
        id: 3,
        pose: at(0.0, 0.0, 0.0),
        parts: &many,
    }];
    assert_eq!(h.record(2, &wide).unwrap_err().code(), "too_many");
    assert_eq!(h, before);
}

#[test]
fn samples_are_kept_in_id_order_and_ties_go_to_the_lower_id() {
    let mut h = history(4);
    let samples = [
        HitSample {
            id: 9,
            pose: at(0.0, 0.0, 5.0),
            parts: &[SPHERE],
        },
        HitSample {
            id: 3,
            pose: at(0.0, 0.0, 5.0),
            parts: &[SPHERE],
        },
    ];
    h.record(0, &samples).unwrap();
    let w = h.window_for(HitTime::at(0)).unwrap();
    assert_eq!(w.poses().map(|(id, _)| id).collect::<Vec<_>>(), [3, 9]);
    let hit = w.raycast(ray_z(0.0, 0.0), |_| true).unwrap();
    assert_eq!(hit.id, 3);
    let hit = w.raycast(ray_z(0.0, 0.0), |id| id != 3).unwrap();
    assert_eq!(hit.id, 9);
}

#[test]
fn ray_sphere_capsule_and_box() {
    let mut h = history(4);
    let capsule = HitPart::new(
        HitVolume::Capsule {
            radius: 0.5,
            half_height: 1.0,
        },
        2,
    );
    let boxed = HitPart::new(
        HitVolume::Box {
            half_extents: Vec3::new(1.0, 0.5, 0.25),
        },
        3,
    );
    let samples = [
        HitSample {
            id: 1,
            pose: at(0.0, 0.0, 10.0),
            parts: &[SPHERE],
        },
        HitSample {
            id: 2,
            pose: at(5.0, 0.0, 10.0),
            parts: &[capsule],
        },
        HitSample {
            id: 3,
            pose: Transform::new(Vec3::new(10.0, 0.0, 10.0), quarter_turn_y()),
            parts: &[boxed],
        },
    ];
    h.record(0, &samples).unwrap();
    let t = HitTime::at(0);
    let cast = |x: f32, y: f32| h.raycast(t, ray_z(x, y), |_| true).unwrap();

    let s = cast(0.0, 0.0).unwrap();
    assert_eq!((s.id, s.tag), (1, 1));
    assert!((s.distance - 9.5).abs() < 1e-5);
    assert!((s.normal.z + 1.0).abs() < 1e-5);
    assert!(cast(0.0, 0.6).is_none());

    // Capsule side, then the upper cap (centre y = 1, radius 0.5).
    let c = cast(5.0, 0.0).unwrap();
    assert_eq!((c.id, c.part, c.tag), (2, 0, 2));
    assert!((c.distance - 9.5).abs() < 1e-5);
    let cap = cast(5.0, 1.3).unwrap();
    let expect = 10.0 - crate::linalg::sqrt(0.25 - 0.09);
    assert!((cap.distance - expect).abs() < 1e-5, "{}", cap.distance);
    assert!(cast(5.0, 1.6).is_none());

    // The box turned a quarter about Y: its local X (half 1.0) now lies along world Z.
    let b = cast(10.0, 0.0).unwrap();
    assert_eq!((b.id, b.tag), (3, 3));
    assert!((b.distance - 9.0).abs() < 1e-5, "{}", b.distance);
    assert!((b.normal.z + 1.0).abs() < 1e-5, "{:?}", b.normal);
    assert!(cast(10.3, 0.0).is_none(), "local Z half 0.25 is world X");
    assert!(cast(10.0, 0.6).is_none());

    // Starting inside a part is distance 0.
    let inside = h
        .raycast(
            t,
            HitRay::new(Vec3::new(0.0, 0.0, 10.0), Vec3::X, 1.0).unwrap(),
            |_| true,
        )
        .unwrap()
        .unwrap();
    assert_eq!((inside.id, inside.distance), (1, 0.0));

    // Beyond max_distance is no hit.
    let short = HitRay::new(Vec3::ZERO, Vec3::Z, 9.0).unwrap();
    assert!(h.raycast(t, short, |_| true).unwrap().is_none());
}

#[test]
fn part_offsets_and_tags_follow_the_pose() {
    let mut h = history(4);
    let head = HitPart::new(HitVolume::Sphere { radius: 0.2 }, 7).at(at(0.0, 1.0, 0.0));
    let body = HitPart::new(
        HitVolume::Box {
            half_extents: Vec3::new(0.3, 0.5, 0.3),
        },
        8,
    );
    h.record(
        0,
        &[HitSample {
            id: 4,
            pose: at(2.0, 0.0, 6.0),
            parts: &[body, head],
        }],
    )
    .unwrap();
    let hit = h
        .raycast(HitTime::at(0), ray_z(2.0, 1.0), |_| true)
        .unwrap()
        .unwrap();
    assert_eq!((hit.part, hit.tag), (1, 7));
    let hit = h
        .raycast(HitTime::at(0), ray_z(2.0, 0.0), |_| true)
        .unwrap()
        .unwrap();
    assert_eq!((hit.part, hit.tag), (0, 8));
}

#[test]
fn rotations_blend_on_the_short_arc() {
    let mut h = history(4);
    let q = quarter_turn_y();
    let neg = Quaternion::new(-q.v, -q.s);
    h.record(
        0,
        &[HitSample {
            id: 1,
            pose: Transform::IDENTITY,
            parts: &[],
        }],
    )
    .unwrap();
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: Transform::new(Vec3::ZERO, neg),
            parts: &[],
        }],
    )
    .unwrap();
    let w = h.window_for(HitTime::new(0, 0.5).unwrap()).unwrap();
    let mid = w.entity(1).unwrap().0.q;
    // The eighth turn about +Y either way; the sign of `neg` must not flip the path.
    let x = mid.rotate(Vec3::X);
    let h2 = core::f32::consts::FRAC_1_SQRT_2;
    assert!((x.x - h2).abs() < 1e-5 && (x.z + h2).abs() < 1e-5, "{x:?}");
}

#[test]
fn entities_missing_from_the_next_frame_hold_and_new_ones_wait() {
    let mut h = history(4);
    h.record(
        0,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 5.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    h.record(
        1,
        &[HitSample {
            id: 2,
            pose: at(3.0, 0.0, 5.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let w = h.window_for(HitTime::new(0, 0.5).unwrap()).unwrap();
    assert_eq!(w.poses().collect::<Vec<_>>(), [(1, at(0.0, 0.0, 5.0))]);
    assert!(w.entity(2).is_none());
}

/// A target walks +X one metre per tick. Ticks 0..20 are recorded, then the game rolls back to
/// tick 8 and re-simulates 8..20 with the target walking +Y instead. Each of the 12 re-simulated
/// ticks is queried right after it is recorded, and the rewound pose is the new one, never the old.
#[test]
fn rollback_across_12_ticks_rewrites_the_history_with_a_hit_query_each_tick() {
    let mut h = history(64);
    let walk_x = |t: u64| at(t as f32, 0.0, 10.0);
    let walk_y = |t: u64| at(8.0, (t - 8) as f32, 10.0);
    for t in 0..20 {
        h.record(
            t,
            &[HitSample {
                id: 5,
                pose: walk_x(t),
                parts: &[SPHERE],
            }],
        )
        .unwrap();
    }
    let before_rollback = h.raycast(HitTime::at(12), ray_z(12.0, 0.0), |_| true).unwrap();
    assert_eq!(before_rollback.map(|h| h.id), Some(5));

    h.rewind_to(8);
    assert_eq!(h.newest(), Some(7));
    for t in 8..20 {
        h.record(
            t,
            &[HitSample {
                id: 5,
                pose: walk_y(t),
                parts: &[SPHERE],
            }],
        )
        .unwrap();
        let now = h
            .raycast(HitTime::at(t), ray_z(8.0, (t - 8) as f32), |_| true)
            .unwrap();
        assert_eq!(now.map(|h| (h.id, h.distance)), Some((5, 9.5)), "tick {t}");
        if t > 8 {
            let old = h.raycast(HitTime::at(t), ray_z(t as f32, 0.0), |_| true).unwrap();
            assert!(old.is_none(), "tick {t}: the pre-rollback pose must be gone");
            let mid = HitTime::new(t - 1, 0.5).unwrap();
            let blended = h
                .raycast(mid, ray_z(8.0, (t - 8) as f32 - 0.5), |_| true)
                .unwrap();
            assert_eq!(blended.map(|h| h.id), Some(5), "tick {t}");
        }
    }
    // Ticks before the rollback are untouched.
    for t in 0..8 {
        let w = h.window_for(HitTime::at(t)).unwrap();
        assert_eq!(w.entity(5).unwrap().0, walk_x(t));
    }
    assert_eq!(h.len(), 20);
}

#[test]
fn recording_in_the_past_also_rewinds() {
    let mut h = history(8);
    for t in 0..6 {
        h.record(
            t,
            &[HitSample {
                id: 1,
                pose: at(t as f32, 0.0, 0.0),
                parts: &[],
            }],
        )
        .unwrap();
    }
    h.record(
        3,
        &[HitSample {
            id: 1,
            pose: at(-3.0, 0.0, 0.0),
            parts: &[],
        }],
    )
    .unwrap();
    assert_eq!(h.ticks().collect::<Vec<_>>(), [0, 1, 2, 3]);
    assert_eq!(
        h.window_for(HitTime::at(3)).unwrap().entity(1).unwrap().0.p.x,
        -3.0
    );
}

#[test]
fn a_full_ring_reuses_its_vectors() {
    let mut h = history(4);
    let parts = [SPHERE; 4];
    let samples: Vec<HitSample<'_>> = (0..32)
        .map(|i| HitSample {
            id: i,
            pose: at(i as f32, 0.0, 0.0),
            parts: &parts,
        })
        .collect();
    for t in 0..8 {
        h.record(t, &samples).unwrap();
    }
    let caps: Vec<(usize, usize)> = h
        .frames
        .iter()
        .map(|f| (f.entries.capacity(), f.parts.capacity()))
        .collect();
    for t in 8..40 {
        h.record(t, &samples).unwrap();
    }
    let after: Vec<(usize, usize)> = h
        .frames
        .iter()
        .map(|f| (f.entries.capacity(), f.parts.capacity()))
        .collect();
    assert_eq!(caps, after);
    assert_eq!(h.len(), 4);
}

#[test]
fn save_load_round_trip_and_hash() {
    let mut h = history(8);
    let capsule = HitPart::new(
        HitVolume::Capsule {
            radius: 0.4,
            half_height: 0.0,
        },
        2,
    )
    .at(Transform::new(Vec3::new(0.0, -0.0, 1.0), quarter_turn_y()));
    for t in 3..9 {
        h.record(
            t,
            &[
                HitSample {
                    id: 2,
                    pose: at(t as f32, -0.0, 1.0),
                    parts: &[SPHERE, capsule],
                },
                HitSample {
                    id: 1,
                    pose: at(0.0, 0.0, 0.0),
                    parts: &[],
                },
            ],
        )
        .unwrap();
    }
    let bytes = state::to_bytes(&h).unwrap();
    let back: HitHistory = state::from_bytes(&bytes, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(back, h);
    assert_eq!(state::to_bytes(&back).unwrap(), bytes);
    assert_eq!(back.state_hash(), h.state_hash());

    let mut moved = h.clone();
    moved
        .record(
            8,
            &[HitSample {
                id: 2,
                pose: at(8.5, 0.0, 1.0),
                parts: &[SPHERE, capsule],
            }],
        )
        .unwrap();
    assert_ne!(moved.state_hash(), h.state_hash());

    for len in 0..bytes.len() {
        assert!(state::from_bytes::<HitHistory>(&bytes[..len], DetReadLimits::DEFAULT).is_err());
    }
}

#[test]
fn load_checks_its_invariants() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 0.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    h.record(
        2,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 0.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let good = state::to_bytes(&h).unwrap();
    let load = |b: &[u8]| state::from_bytes::<HitHistory>(b, DetReadLimits::DEFAULT);
    // settings (12) + frame count (4) + first tick (8): make the second tick equal the first.
    let mut bad = good.clone();
    let frame_len = (good.len() - 16) / 2;
    let second_tick = 16 + frame_len;
    bad[second_tick..second_tick + 8].copy_from_slice(&1u64.to_le_bytes());
    assert_eq!(load(&bad).unwrap_err().code(), "bad_value");
    let mut bad = good.clone();
    bad[0..4].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(load(&bad).unwrap_err().code(), "bad_value");
    // The sphere's volume kind byte: settings 12, count 4, tick 8, entities 4, id 8, pose 28, parts 4.
    let kind_at = 12 + 4 + 8 + 4 + 8 + 28 + 4;
    let mut bad = good.clone();
    bad[kind_at] = 9;
    assert_eq!(load(&bad).unwrap_err().code(), "bad_value");
    let mut bad = good;
    bad[kind_at + 1..kind_at + 5].copy_from_slice(&(-1.0f32).to_le_bytes());
    assert_eq!(load(&bad).unwrap_err().code(), "bad_value");
}

#[test]
fn eviction_and_rewind_have_identical_bytes_after_restore() {
    let mut a = history(4);
    for tick in 0..12 {
        a.record(
            tick,
            &[HitSample {
                id: 7,
                pose: at(tick as f32, -0.0, 3.0),
                parts: &[SPHERE],
            }],
        )
        .unwrap();
    }
    assert_eq!(a.ticks().collect::<Vec<_>>(), [8, 9, 10, 11]);
    let bytes = state::to_bytes(&a).unwrap();
    let mut b: HitHistory = state::from_bytes(&bytes, DetReadLimits::DEFAULT).unwrap();
    a.rewind_to(10);
    b.rewind_to(10);
    for tick in 10..18 {
        let samples = [HitSample {
            id: 7,
            pose: at(-(tick as f32), -0.0, 3.0),
            parts: &[SPHERE],
        }];
        a.record(tick, &samples).unwrap();
        b.record(tick, &samples).unwrap();
        assert_eq!(state::to_bytes(&a).unwrap(), state::to_bytes(&b).unwrap());
        assert_eq!(a.state_hash(), b.state_hash());
        let ray = ray_z(-(tick as f32), 0.0);
        assert_eq!(
            a.raycast(HitTime::at(tick), ray, |_| true).unwrap(),
            b.raycast(HitTime::at(tick), ray, |_| true).unwrap()
        );
    }
    assert_eq!(a.ticks().collect::<Vec<_>>(), [14, 15, 16, 17]);
    assert_eq!(a.window_for(HitTime::at(13)).unwrap_err().code(), "too_old");
}

#[test]
fn large_finite_ray_directions_still_normalize_to_unit_length() {
    let ray = HitRay::new(Vec3::ZERO, Vec3::new(f32::MAX, 0.0, 0.0), 100.0).unwrap();
    assert_eq!(ray.dir, Vec3::X);
    assert!(HitRay::new(Vec3::new(f32::MAX, 0.0, 0.0), Vec3::Z, 100.0).is_none());
}

#[test]
fn invalid_rotations_and_overflowing_history_geometry_are_refused_atomically() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: Transform::IDENTITY,
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let before = state::to_bytes(&h).unwrap();
    for pose in [
        Transform::new(Vec3::ZERO, Quaternion::new(Vec3::ZERO, 0.0)),
        Transform::new(Vec3::ZERO, Quaternion::new(Vec3::new(f32::MAX, 0.0, 0.0), 1.0)),
        at(f32::MAX, 0.0, 0.0),
    ] {
        assert_eq!(
            h.record(
                1,
                &[HitSample {
                    id: 2,
                    pose,
                    parts: &[SPHERE]
                }]
            )
            .unwrap_err()
            .code(),
            "invalid_sample"
        );
        assert_eq!(state::to_bytes(&h).unwrap(), before);
    }
    let invalid_parts = [
        HitPart::new(HitVolume::Sphere { radius: f32::MAX }, 0),
        SPHERE.at(Transform::new(Vec3::ZERO, Quaternion::new(Vec3::ZERO, 0.0))),
    ];
    for part in invalid_parts {
        assert_eq!(
            h.record(
                1,
                &[HitSample {
                    id: 2,
                    pose: Transform::IDENTITY,
                    parts: &[part]
                }]
            )
            .unwrap_err()
            .code(),
            "invalid_sample"
        );
        assert_eq!(state::to_bytes(&h).unwrap(), before);
    }
    for offset in [36, 48, 60, 69, 97] {
        let mut bad = before.clone();
        bad[offset..offset + 4].copy_from_slice(&f32::MAX.to_le_bytes());
        assert_eq!(
            state::from_bytes::<HitHistory>(&bad, DetReadLimits::DEFAULT)
                .unwrap_err()
                .code(),
            "bad_value",
            "offset {offset}"
        );
    }
}

#[test]
fn every_history_length_is_bounded_before_decoding() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: Transform::IDENTITY,
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let bytes = state::to_bytes(&h).unwrap();
    for offset in [12, 24, 64] {
        let mut bad = bytes.clone();
        bad[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            state::from_bytes::<HitHistory>(&bad, DetReadLimits::DEFAULT)
                .unwrap_err()
                .code(),
            "length_limit",
            "offset {offset}"
        );
    }
}

#[test]
fn queries_validate_public_time_and_ray_fields() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 3.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    h.record(
        2,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 3.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    for frac in [-1.0, 1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(
            h.window_for(HitTime { tick: 1, frac }).unwrap_err().code(),
            "bad_time"
        );
    }
    let valid = ray_z(0.0, 0.0);
    for ray in [
        HitRay {
            dir: Vec3::ZERO,
            ..valid
        },
        HitRay {
            dir: Vec3::new(f32::MAX, 0.0, 0.0),
            ..valid
        },
        HitRay {
            origin: Vec3::new(f32::MAX, 0.0, 0.0),
            ..valid
        },
        HitRay {
            max_distance: f32::NAN,
            ..valid
        },
    ] {
        assert!(h.raycast(HitTime::at(1), ray, |_| true).unwrap().is_none());
    }
}

#[test]
fn tiny_sphere_normals_remain_finite() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: at(0.0, 0.0, 3.0),
            parts: &[HitPart::new(
                HitVolume::Sphere {
                    radius: f32::from_bits(1),
                },
                1,
            )],
        }],
    )
    .unwrap();
    let hit = h
        .raycast(HitTime::at(1), ray_z(0.0, 0.0), |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(hit.distance, 3.0);
    assert_eq!(hit.normal, -Vec3::Z);
    assert!(hit.point.is_finite());
}

#[test]
fn tiny_off_axis_sphere_normals_remain_unit_length() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: at(1.0, 1.0, 1.0),
            parts: &[HitPart::new(HitVolume::Sphere { radius: 1.0e-20 }, 1)],
        }],
    )
    .unwrap();
    let ray = HitRay::new(Vec3::ZERO, Vec3::new(1.0, 1.0, 1.0), 100.0).unwrap();
    let hit = h.raycast(HitTime::at(1), ray, |_| true).unwrap().unwrap();
    assert!((hit.normal.length_squared() - 1.0).abs() < 1.0e-5);
}

/// Axis-aligned box planes, outward, solid `n · p <= w`. Order is +X, -X, +Y, -Y, +Z, -Z.
fn box_planes(centre: [f32; 3], half: [f32; 3]) -> [[f32; 4]; 6] {
    let [cx, cy, cz] = centre;
    let [hx, hy, hz] = half;
    [
        [1.0, 0.0, 0.0, cx + hx],
        [-1.0, 0.0, 0.0, -cx + hx],
        [0.0, 1.0, 0.0, cy + hy],
        [0.0, -1.0, 0.0, -cy + hy],
        [0.0, 0.0, 1.0, cz + hz],
        [0.0, 0.0, -1.0, -cz + hz],
    ]
}

fn hull_of(id: u64, part: u32, planes: &[[f32; 4]], centre: Vec3, radius: f32) -> HistoryHull<'_> {
    HistoryHull {
        id,
        part,
        tag: part + 1,
        offset: Transform::IDENTITY,
        planes,
        bound_centre: centre,
        bound_radius: radius,
    }
}

/// Chassis, turret and fin of a notched body. The point (1.3, 1.4, 0) sits in none of them.
fn notch_parts() -> ([[[f32; 4]; 6]; 3], [Vec3; 3], [f32; 3]) {
    let specs = [
        ([0.0, -0.15, 0.0], [2.0, 0.35, 2.0]),
        ([0.0, 1.2, 0.0], [0.4, 1.0, 0.5]),
        ([-1.8, 1.1, 0.0], [0.2, 0.9, 0.5]),
    ];
    let mut planes = [[[0.0; 4]; 6]; 3];
    let mut centres = [Vec3::ZERO; 3];
    let mut radii = [0.0; 3];
    for (i, (c, h)) in specs.iter().enumerate() {
        planes[i] = box_planes(*c, *h);
        centres[i] = Vec3::new(c[0], c[1], c[2]);
        radii[i] = Vec3::new(h[0], h[1], h[2]).length();
    }
    (planes, centres, radii)
}

#[test]
fn cast_hulls_misses_a_notch_that_a_recorded_sphere_hits() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 3,
            pose: Transform::IDENTITY,
            parts: &[HitPart::new(HitVolume::Sphere { radius: 20.0 }, 9)],
        }],
    )
    .unwrap();
    let time = HitTime::at(1);
    let origin = Vec3::new(1.3, 1.4, 0.0);
    let ray = HitRay::new(origin, -Vec3::Z, 100.0).unwrap();
    let stand_in = h.raycast(time, ray, |_| true).unwrap().unwrap();
    assert_eq!(stand_in.distance.to_bits(), 0.0f32.to_bits());
    assert_eq!(stand_in.id, 3);

    let (planes, centres, radii) = notch_parts();
    let hulls = [
        hull_of(3, 0, &planes[0], centres[0], radii[0]),
        hull_of(3, 1, &planes[1], centres[1], radii[1]),
        hull_of(3, 2, &planes[2], centres[2], radii[2]),
    ];
    let through = h
        .cast_hulls(
            time,
            Vec3::new(1.3, 1.4, 5.0),
            Vec3::new(1.3, 1.4, -5.0),
            0.0,
            &hulls,
            |_| true,
        )
        .unwrap();
    assert!(through.is_none());

    let turret = h
        .cast_hulls(
            time,
            Vec3::new(0.0, 1.2, 5.0),
            Vec3::new(0.0, 1.2, -5.0),
            0.0,
            &hulls,
            |_| true,
        )
        .unwrap()
        .unwrap();
    assert_eq!(turret.id, 3);
    assert_eq!(turret.part, 1);
    assert_eq!(turret.distance.to_bits(), 4.5f32.to_bits());
    assert_eq!(turret.point.z.to_bits(), 0.5f32.to_bits());
    assert_eq!(turret.normal, Vec3::Z);
}

#[test]
fn cast_hulls_uses_the_blended_pose() {
    let mut h = history(4);
    h.record(
        0,
        &[HitSample {
            id: 7,
            pose: at(0.0, 0.0, 0.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    h.record(
        1,
        &[HitSample {
            id: 7,
            pose: at(4.0, 0.0, 0.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let time = HitTime::new(0, 0.5).unwrap();
    let (pose, _) = h.window_for(time).unwrap().entity(7).unwrap();
    let turret = box_planes([0.0, 1.2, 0.0], [0.4, 1.0, 0.5]);
    let hulls = [hull_of(
        7,
        0,
        &turret,
        Vec3::new(0.0, 1.2, 0.0),
        Vec3::new(0.4, 1.0, 0.5).length(),
    )];
    let x = pose.p.x;
    let hit = h
        .cast_hulls(
            time,
            Vec3::new(x, 1.2, 5.0),
            Vec3::new(x, 1.2, -5.0),
            0.0,
            &hulls,
            |_| true,
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.distance.to_bits(), 4.5f32.to_bits());
    assert_eq!(hit.point.x.to_bits(), x.to_bits());
    assert_eq!(hit.point.z.to_bits(), 0.5f32.to_bits());
    assert_eq!(hit.normal, Vec3::Z);
    assert!(
        h.cast_hulls(
            time,
            Vec3::new(0.0, 1.2, 5.0),
            Vec3::new(0.0, 1.2, -5.0),
            0.0,
            &hulls,
            |_| true,
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn cast_hulls_inside_reports_only_when_moving_deeper() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 1,
            pose: Transform::IDENTITY,
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let time = HitTime::at(1);
    let unit = box_planes([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]);
    let hulls = [hull_of(1, 0, &unit, Vec3::ZERO, sqrt(3.0))];
    let inside = Vec3::new(0.0, 0.0, 0.5);
    assert!(
        h.cast_hulls(time, inside, inside, 0.0, &hulls, |_| true)
            .unwrap()
            .is_none()
    );
    assert!(
        h.cast_hulls(time, inside, Vec3::new(0.0, 0.0, 1.5), 0.0, &hulls, |_| true,)
            .unwrap()
            .is_none()
    );
    let deeper = h
        .cast_hulls(time, inside, Vec3::new(0.0, 0.0, -0.5), 0.0, &hulls, |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(deeper.distance.to_bits(), 0.0f32.to_bits());
    assert_eq!(deeper.point, inside);
    assert_eq!(deeper.normal, Vec3::Z);

    let ray_out = HitRay::new(inside, Vec3::Z, 10.0).unwrap();
    let ray_in = HitRay::new(inside, -Vec3::Z, 10.0).unwrap();
    assert!(
        h.raycast_hulls(time, ray_out, &hulls, |_| true)
            .unwrap()
            .is_none()
    );
    let hit = h.raycast_hulls(time, ray_in, &hulls, |_| true).unwrap().unwrap();
    assert_eq!(hit.distance.to_bits(), 0.0f32.to_bits());
    assert_eq!(hit.normal, Vec3::Z);
    assert_eq!(hit.point, inside);
}

#[test]
fn empty_hull_list_matches_raycast_bit_for_bit() {
    let mut h = history(4);
    h.record(
        1,
        &[HitSample {
            id: 4,
            pose: at(0.0, 0.0, 3.0),
            parts: &[SPHERE],
        }],
    )
    .unwrap();
    let time = HitTime::at(1);
    let ray = ray_z(0.0, 0.0);
    let plain = h.raycast(time, ray, |_| true).unwrap().unwrap();
    let same = h.raycast_consistent(time, ray, &[], |_| true).unwrap().unwrap();
    assert_eq!(plain.id, same.id);
    assert_eq!(plain.part, same.part);
    assert_eq!(plain.tag, same.tag);
    assert_eq!(plain.distance.to_bits(), same.distance.to_bits());
    assert_eq!(plain.point.x.to_bits(), same.point.x.to_bits());
    assert_eq!(plain.point.y.to_bits(), same.point.y.to_bits());
    assert_eq!(plain.point.z.to_bits(), same.point.z.to_bits());
    assert_eq!(plain.normal.x.to_bits(), same.normal.x.to_bits());
    assert_eq!(plain.normal.y.to_bits(), same.normal.y.to_bits());
    assert_eq!(plain.normal.z.to_bits(), same.normal.z.to_bits());
}

#[test]
fn consistent_ray_ignores_a_sphere_stand_in_for_a_hulled_id() {
    let mut h = history(4);
    let far = HitPart::new(HitVolume::Sphere { radius: 0.5 }, 2);
    h.record(
        1,
        &[
            HitSample {
                id: 1,
                pose: Transform::IDENTITY,
                parts: &[HitPart::new(HitVolume::Sphere { radius: 50.0 }, 1)],
            },
            HitSample {
                id: 2,
                pose: at(1.3, 1.4, -8.0),
                parts: &[far],
            },
        ],
    )
    .unwrap();
    let time = HitTime::at(1);
    let ray = HitRay::new(Vec3::new(1.3, 1.4, 0.0), -Vec3::Z, 100.0).unwrap();
    let stand_in = h.raycast(time, ray, |_| true).unwrap().unwrap();
    assert_eq!(stand_in.id, 1);
    assert_eq!(stand_in.distance.to_bits(), 0.0f32.to_bits());

    let (planes, centres, radii) = notch_parts();
    // This box lies on the ray. Its id is not in the window, so the cast must skip it.
    let decoy = box_planes([1.3, 1.4, -2.0], [0.5, 0.5, 0.5]);
    let hulls = [
        hull_of(1, 0, &planes[0], centres[0], radii[0]),
        hull_of(1, 1, &planes[1], centres[1], radii[1]),
        hull_of(1, 2, &planes[2], centres[2], radii[2]),
        hull_of(99, 0, &decoy, Vec3::new(1.3, 1.4, -2.0), 0.5 * sqrt(3.0)),
    ];
    let hit = h
        .raycast_consistent(time, ray, &hulls, |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(hit.id, 2);
    assert_eq!(hit.distance.to_bits(), 7.5f32.to_bits());
    assert_eq!(hit.normal, Vec3::Z);
    assert!(
        h.raycast_consistent(time, ray, &hulls, |id| id != 2)
            .unwrap()
            .is_none()
    );
}

/// Each target posed at its own time: a long box that turns a quarter about Y between ticks 1 and
/// 2 is hit at tick 0 and missed at tick 3 by the same ray, whatever time the other target has.
#[test]
fn raycast_targets_poses_each_target_at_its_own_time() {
    const LONG: HitPart = HitPart::new(
        HitVolume::Box {
            half_extents: Vec3 {
                x: 3.0,
                y: 0.5,
                z: 0.5,
            },
        },
        7,
    );
    let mut h = history(8);
    for tick in 0..4 {
        let q = if tick < 2 {
            Quaternion::IDENTITY
        } else {
            quarter_turn_y()
        };
        h.record(
            tick,
            &[
                HitSample {
                    id: 1,
                    pose: Transform::new(Vec3::ZERO, q),
                    parts: &[LONG],
                },
                HitSample {
                    id: 2,
                    pose: at(10.0, 0.0, -5.0),
                    parts: &[SPHERE],
                },
            ],
        )
        .unwrap();
    }
    // Along +Z at x = 2.5: inside the unturned box's length, outside the turned box's width.
    let ray = HitRay::new(Vec3::new(2.5, 0.0, -10.0), Vec3::Z, 100.0).unwrap();
    let seen = h.raycast_targets(ray, &[(1, HitTime::at(0))]).unwrap().unwrap();
    assert_eq!((seen.id, seen.tag), (1, 7));
    assert!((seen.distance - 9.5).abs() < 1e-4, "{seen:?}");
    assert_eq!(h.raycast_targets(ray, &[(1, HitTime::at(3))]).unwrap(), None);
    // One target at one time is the filtered whole-window query.
    for t in [HitTime::at(0), HitTime::new(1, 0.5).unwrap(), HitTime::at(3)] {
        assert_eq!(
            h.raycast_targets(ray, &[(1, t)]).unwrap(),
            h.raycast(t, ray, |id| id == 1).unwrap()
        );
    }
    // Two targets at different times: the nearest of the two posed hits.
    let across = HitRay::new(Vec3::new(20.0, 0.0, -5.0), Vec3::new(-1.0, 0.0, 0.0), 100.0).unwrap();
    let hit = h
        .raycast_targets(across, &[(1, HitTime::at(0)), (2, HitTime::at(3))])
        .unwrap()
        .unwrap();
    assert_eq!(hit.id, 2);
    assert!((hit.distance - 9.5).abs() < 1e-4, "{hit:?}");
    // Unknown ids miss; a time the ring cannot answer is an error only when nothing was posed.
    assert_eq!(h.raycast_targets(ray, &[(9, HitTime::at(0))]).unwrap(), None);
    assert_eq!(h.raycast_targets(ray, &[]).unwrap(), None);
    assert_eq!(
        h.raycast_targets(ray, &[(1, HitTime::at(40))]).unwrap_err(),
        HitHistoryError::InFuture { newest: 3 }
    );
    assert_eq!(
        h.raycast_targets(ray, &[(1, HitTime::at(40)), (1, HitTime::at(0))])
            .unwrap()
            .map(|r| r.id),
        Some(1)
    );
    // A non-unit direction through the public fields is not a ray.
    let bad = HitRay {
        dir: Vec3::new(0.0, 0.0, 2.0),
        ..ray
    };
    assert_eq!(h.raycast_targets(bad, &[(1, HitTime::at(0))]).unwrap(), None);
}

const SHIELD: u32 = 0x1;
static PARTS: [HitPart; 1] = [SPHERE];

fn sample(id: u64, z: f32) -> HitSample<'static> {
    HitSample {
        id,
        pose: at(0.0, 0.0, z),
        parts: &PARTS,
    }
}

fn record_pair(h: &mut HitHistory, tick: u64, front_bits: u32) {
    h.record(tick, &[sample(1, 5.0), sample(2, 10.0)]).unwrap();
    h.set_hit_bits(tick, &[(1, front_bits), (2, 0)]).unwrap();
}

fn along_z() -> HitRay {
    HitRay::new(Vec3::ZERO, Vec3::Z, 100.0).unwrap()
}

#[test]
fn raycast_bits_hits_the_target_behind_a_shield() {
    let mut h = history(32);
    for tick in 10..=15 {
        let word = if (10..14).contains(&tick) { SHIELD } else { 0 };
        record_pair(&mut h, tick, word);
    }
    let open = |_: u64, bits: u32| bits & SHIELD == 0;
    let early = h.raycast_bits(HitTime::at(12), along_z(), open).unwrap().unwrap();
    assert_eq!(early.id, 2);
    assert_eq!(early.distance.to_bits(), 9.5f32.to_bits());
    assert_eq!(early.bits, 0);
    let late = h.raycast_bits(HitTime::at(15), along_z(), open).unwrap().unwrap();
    assert_eq!(late.id, 1);
    assert_eq!(late.distance.to_bits(), 4.5f32.to_bits());
    assert_eq!(late.bits, 0);
    // The id-only ray still hits the front target while its shield word is set.
    let present = h.raycast(HitTime::at(12), along_z(), |_| true).unwrap().unwrap();
    assert_eq!(present.id, 1);
    assert_eq!(present.bits, SHIELD);
}

#[test]
fn the_nearer_word_wins_and_a_missing_later_entry_keeps_the_earlier_one() {
    let mut h = history(8);
    record_pair(&mut h, 12, 0);
    record_pair(&mut h, 13, SHIELD);
    let word = |history: &HitHistory, frac: f32| {
        history
            .window_for(HitTime::new(12, frac).unwrap())
            .unwrap()
            .hit_bits(1)
            .unwrap()
    };
    assert_eq!(word(&h, 0.4), 0);
    assert_eq!(word(&h, 0.5), 0);
    assert_eq!(word(&h, 0.6), SHIELD);
    let hit = h
        .raycast_bits(HitTime::new(12, 0.6).unwrap(), along_z(), |_, bits| {
            bits & SHIELD == 0
        })
        .unwrap()
        .unwrap();
    assert_eq!(hit.id, 2);

    // Entity 1 is absent from tick 13, so 12.6 still reads tick 12's word.
    h.record(13, &[sample(2, 10.0)]).unwrap();
    h.set_hit_bits(13, &[(2, 0)]).unwrap();
    assert_eq!(word(&h, 0.6), 0);
    let held = h
        .raycast_bits(HitTime::new(12, 0.6).unwrap(), along_z(), |_, _| true)
        .unwrap()
        .unwrap();
    assert_eq!(held.id, 1);
    assert_eq!(held.bits, 0);
}

#[test]
fn two_histories_cast_the_same_hit() {
    fn once() -> (u64, u32, u32, [u32; 3]) {
        let mut h = history(32);
        for tick in 10..=15 {
            let word = if (10..14).contains(&tick) { SHIELD } else { 0 };
            record_pair(&mut h, tick, word);
        }
        let hit = h
            .raycast_bits(HitTime::at(15), along_z(), |_, bits| bits & SHIELD == 0)
            .unwrap()
            .unwrap();
        (
            hit.id,
            hit.distance.to_bits(),
            hit.bits,
            hit.point.to_array().map(f32::to_bits),
        )
    }
    assert_eq!(once(), once());
    let (id, distance, bits, _) = once();
    assert_eq!(id, 1);
    assert_eq!(distance, 4.5f32.to_bits());
    assert_eq!(bits, 0);
}

#[test]
fn hit_bits_are_four_bytes_and_stay_out_of_the_saved_body() {
    assert_eq!(2_000 * 64 * 4, 512_000);
    assert_eq!(512_000, 500 * 1024);
    let mut h = HitHistory::new(HitHistorySettings {
        capacity_ticks: 64,
        max_entities: 2_000,
        ..HitHistorySettings::default()
    })
    .unwrap();
    let samples: Vec<HitSample<'_>> = (0..2_000).map(|id| sample(id, 0.0)).collect();
    for tick in 0..64 {
        h.record(tick, &samples).unwrap();
    }
    assert_eq!(h.hit_bits_bytes(), 512_000);

    let mut small = history(4);
    small.record(1, &[sample(1, 0.0)]).unwrap();
    let saved = small.clone();
    let bytes = state::to_bytes(&small).unwrap();
    let hash = small.state_hash();
    small.set_hit_bits(1, &[(1, SHIELD)]).unwrap();
    assert_eq!(state::to_bytes(&small).unwrap(), bytes);
    assert_eq!(small.state_hash(), hash);
    assert_ne!(small, saved);
    assert_eq!(
        small.set_hit_bits(9, &[(1, 1)]).unwrap_err().code(),
        "missing_tick"
    );
    small.set_hit_bits(1, &[(99, 5)]).unwrap();
    assert_eq!(
        small.window_for(HitTime::at(1)).unwrap().hit_bits(1),
        Some(SHIELD)
    );
    let loaded: HitHistory = state::from_bytes(&bytes, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(loaded, saved);
    assert_eq!(loaded.window_for(HitTime::at(1)).unwrap().hit_bits(1), Some(0));
}
