// SPDX-License-Identifier: MPL-2.0
//! Node-beam frame budgets and determinism: frames over the node or beam budget are refused with a
//! named error, a saved frame continues bit for bit, and a batch of frames gives the same bytes for
//! any number of worker threads.

use regia_phys_core::node_beam::{
    BeamMaterial, BoxFrameDef, ContactPlane, FrameDef, MAX_BEAMS, MAX_NODES, NodeBeamError, NodeBeamFrame,
    SolverConfig, StepInput, StiffRegion, step_frames,
};
use regia_phys_core::state::{self, DetReadLimits};
use regia_phys_core::{Quaternion, SerialExecutor, StateHash, TaskExecutor, Vec3};

const DT: f32 = 1.0 / 60.0;

/// Runs worker `0` on the calling thread and workers `1..` on scoped OS threads.
struct ScopedThreads(usize);

impl TaskExecutor for ScopedThreads {
    fn max_concurrency(&self) -> usize {
        self.0
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let actual = core::cmp::max(1, core::cmp::min(worker_count, self.0));
        if actual <= 1 {
            f(0);
            return;
        }
        std::thread::scope(|scope| {
            for worker in 1..actual {
                scope.spawn(move || f(worker));
            }
            f(0);
        });
    }
}

/// A 72-node, 404-beam steel frame that crashes: variant `i` changes its tilt, speed and spin.
fn crash_frame(i: usize) -> NodeBeamFrame {
    let k = i as f32;
    let mut def = BoxFrameDef {
        bounds_min: Vec3::new(-0.9, -0.6, -2.2),
        bounds_max: Vec3::new(0.9, 0.6, 2.2),
        cells: [3, 2, 5],
        mass: 1200.0 + 50.0 * k,
        material: BeamMaterial {
            // The crash mostly crushes the frame: tension beams stretch by a few tenths of a percent.
            // Steel this brittle breaks soon after it yields, so the crash also removes beams.
            break_strain: 0.002,
            ..BeamMaterial::STEEL_TUBE
        },
        engine_block: Some(StiffRegion {
            min: Vec3::new(-1.0, -0.7, 1.2),
            max: Vec3::new(1.0, 0.7, 2.3),
            stiffness_scale: 4.0,
            strength_scale: 4.0,
            mass: 200.0,
        }),
    }
    .build()
    .expect("box frame");
    let tilt = Quaternion::new(Vec3::new(0.05 * k, 0.3 - 0.04 * k, 0.1), 1.0).normalize();
    def.place(tilt, Vec3::new(0.0, 2.2, 0.0));
    def.set_motion(
        Vec3::new(1.0 + k, -12.0 - k, 14.0 + 2.0 * k),
        Vec3::new(0.5 * k, 1.0, -0.3 * k),
        Vec3::new(0.0, 2.2, 0.0),
    );
    NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame")
}

/// A ground and a wall the crash frames hit.
fn planes() -> [ContactPlane; 2] {
    [
        ContactPlane {
            normal: Vec3::Y,
            offset: 0.0,
            friction: 0.7,
        },
        ContactPlane {
            normal: Vec3::new(0.0, 0.0, -1.0),
            offset: -4.0,
            friction: 0.4,
        },
    ]
}

fn crash_step(frame: &mut NodeBeamFrame) {
    frame.step(&StepInput {
        dt: DT,
        gravity: Vec3::new(0.0, -9.81, 0.0),
        planes: &planes(),
    });
}

fn bytes(frame: &NodeBeamFrame) -> Vec<u8> {
    state::to_bytes(frame).expect("frame bytes")
}

#[test]
fn over_budget_frame_is_refused() {
    assert_eq!((MAX_NODES, MAX_BEAMS), (256, 2048));
    let material = BeamMaterial::STEEL_TUBE;
    let line = |nodes: usize| {
        let mut def = FrameDef::new();
        for i in 0..nodes {
            def.add_node(Vec3::new(0.1 * i as f32, 0.0, 0.0), 1.0);
        }
        def
    };

    let def = line(MAX_NODES + 1);
    let error = NodeBeamFrame::new(&def, SolverConfig::default()).expect_err("257 nodes");
    assert_eq!(error, NodeBeamError::TooManyNodes { count: 257, max: 256 });
    assert_eq!(error.code(), "node_beam_too_many_nodes");
    let text = error.to_string();
    assert!(text.contains("257") && text.contains("256"), "{text}");

    // Exactly at both budgets is accepted; one more beam is refused.
    let mut def = line(MAX_NODES);
    let mut beams = 0;
    'fill: for span in 1..MAX_NODES {
        for a in 0..MAX_NODES - span {
            def.add_beam(a, a + span, &material).expect("beam");
            beams += 1;
            if beams == MAX_BEAMS {
                break 'fill;
            }
        }
    }
    let frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("a frame at both budgets");
    assert_eq!((frame.node_count(), frame.beam_count()), (256, 2048));
    def.add_beam(0, 255, &material).expect("beam");
    let error = NodeBeamFrame::new(&def, SolverConfig::default()).expect_err("2049 beams");
    assert_eq!(
        error,
        NodeBeamError::TooManyBeams {
            count: 2049,
            max: 2048
        }
    );
    assert_eq!(error.code(), "node_beam_too_many_beams");
    let text = error.to_string();
    assert!(text.contains("2049") && text.contains("2048"), "{text}");

    // The box builder refuses a grid over the node budget before it builds anything, and accepts
    // the largest grid under it.
    let grid = |cells: [u32; 3]| BoxFrameDef {
        bounds_min: Vec3::new(-1.0, -0.5, -2.0),
        bounds_max: Vec3::new(1.0, 0.5, 2.0),
        cells,
        mass: 1000.0,
        material,
        engine_block: None,
    };
    assert_eq!(
        grid([8, 3, 7]).build().expect_err("288 nodes"),
        NodeBeamError::TooManyNodes { count: 288, max: 256 }
    );
    assert_eq!(
        grid([4_000_000, 4_000_000, 4_000_000])
            .build()
            .expect_err("a huge grid")
            .code(),
        "node_beam_too_many_nodes"
    );
    let def = grid([7, 3, 7]).build().expect("256 nodes");
    assert_eq!((def.nodes.len(), def.beams.len()), (256, 1704));
    NodeBeamFrame::new(&def, SolverConfig::default()).expect("the largest grid");

    // More than eight substeps is outside the step budget.
    let config = SolverConfig {
        substeps: 9,
        ..SolverConfig::default()
    };
    let error = NodeBeamFrame::new(&line(2), config).expect_err("nine substeps");
    assert_eq!(error.code(), "node_beam_bad_config");
}

#[test]
fn node_beam_save_load_bit_equal() {
    let mut frame = crash_frame(1);
    let mut straight = crash_frame(1);
    for _ in 0..40 {
        crash_step(&mut frame);
        crash_step(&mut straight);
    }
    let saved = bytes(&frame);
    let mut loaded: NodeBeamFrame = state::from_bytes(&saved, DetReadLimits::DEFAULT).expect("load");
    assert_eq!(bytes(&loaded), saved, "a loaded frame saves to the same bytes");
    assert_eq!(loaded.digest(), frame.digest());
    assert_eq!(loaded.state_hash(), frame.state_hash());

    // The header-framed snapshot carries the tick and the same state.
    let snapshot = state::snapshot(&frame, 40).expect("snapshot");
    let (tick, restored) = state::restore::<NodeBeamFrame>(&snapshot).expect("restore");
    assert_eq!(tick, 40);
    assert_eq!(bytes(&restored), saved);

    for step in 0..140 {
        crash_step(&mut loaded);
        crash_step(&mut straight);
        assert_eq!(
            loaded.digest(),
            straight.digest(),
            "diverged {step} steps after the load"
        );
    }
    assert_eq!(bytes(&loaded), bytes(&straight));
    // The crash did something worth saving: beams flowed and some broke.
    assert!(!straight.break_log().is_empty(), "no beam broke in the crash");
    assert_eq!(loaded.break_log(), straight.break_log());
    assert!(
        (0..straight.beam_count()).any(|beam| straight.beam(beam).expect("beam").plastic_strain != 0.0),
        "no beam flowed in the crash"
    );

    // Damaged bytes are refused, never loaded as a frame.
    assert!(state::from_bytes::<NodeBeamFrame>(&saved[..saved.len() - 3], DetReadLimits::DEFAULT).is_err());
    let mut bad = saved.clone();
    bad.extend_from_slice(&[0, 0]);
    assert!(state::from_bytes::<NodeBeamFrame>(&bad, DetReadLimits::DEFAULT).is_err());
}

fn run_batch(executor: &dyn TaskExecutor) -> (Vec<u64>, Vec<Vec<u8>>) {
    let mut frames: Vec<NodeBeamFrame> = (0..12).map(crash_frame).collect();
    let planes = planes();
    let input = StepInput {
        dt: DT,
        gravity: Vec3::new(0.0, -9.81, 0.0),
        planes: &planes,
    };
    let mut digests = Vec::new();
    for _ in 0..90 {
        step_frames(&mut frames, &input, executor);
        digests.extend(frames.iter().map(NodeBeamFrame::digest));
    }
    (digests, frames.iter().map(bytes).collect())
}

#[test]
fn node_beam_thread_count_does_not_matter() {
    let (serial_digests, serial_bytes) = run_batch(&SerialExecutor);
    for threads in [1, 2, 3, 4, 8, 16] {
        let (digests, frame_bytes) = run_batch(&ScopedThreads(threads));
        assert_eq!(digests, serial_digests, "{threads} threads changed a digest");
        assert_eq!(
            frame_bytes, serial_bytes,
            "{threads} threads changed the saved bytes"
        );
    }

    // The batch is the same as stepping each frame alone.
    for (i, expected) in serial_bytes.iter().enumerate().take(3) {
        let mut alone = crash_frame(i);
        for _ in 0..90 {
            crash_step(&mut alone);
        }
        assert_eq!(&bytes(&alone), expected, "frame {i} alone differs from the batch");
    }
    // The frames differ from each other, so a mixed-up hand-out would show.
    assert_ne!(serial_bytes[0], serial_bytes[1]);
}
