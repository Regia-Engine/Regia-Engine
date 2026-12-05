// SPDX-License-Identifier: MPL-2.0
//! The host's compile limit across the first scene and nested pipeline work.

use regia_render::pipeline_warm::{join, join_all};
use regia_render::{PipelineWarmQueue, RenderDevice, WarmMode, WarmTier};

#[test]
fn explicit_workers_survive_first_scene() {
    let workers = if WarmMode::Play.threads() == 1 { 2 } else { 1 };
    let queue = PipelineWarmQueue::new(workers);
    queue.note_scene_frame();
    eprintln!("host requested {workers}, first scene uses {}", queue.threads());
    assert_eq!(queue.threads(), workers);
    let automatic = PipelineWarmQueue::default();
    automatic.set_threads(workers);
    automatic.note_scene_frame();
    assert_eq!(automatic.threads(), workers);
}

#[test]
fn one_queue_worker_builds_nested_forks_on_its_own_thread() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let queue = PipelineWarmQueue::new(1);
    queue.set_engine_jobs(false);
    let (tx, rx) = std::sync::mpsc::channel();
    queue.push(WarmTier::Boot, "nested compiles", move |_| {
        let root = std::thread::current().id();
        let jobs: Vec<_> = (0..6)
            .map(|_| {
                move || {
                    let id = || std::thread::current().id() == root;
                    join(id, id)
                }
            })
            .collect();
        tx.send(join_all(jobs)).expect("test receiver");
        Ok(())
    });
    queue.start(&device);
    let branches = rx.recv().expect("nested results");
    queue.shutdown();
    assert_eq!(branches, vec![(true, true); 6]);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an eight-CPU cgroup v2 scope with MemoryMax=2500M"]
fn cgroup_2500_mib_on_eight_cpus() {
    assert_eq!(std::thread::available_parallelism().expect("affinity").get(), 8);
    let queue = PipelineWarmQueue::default();
    eprintln!("boot workers under MemoryMax=2500M: {}", queue.threads());
    assert_eq!(queue.threads(), 2);
    let stats = queue.compile_budget();
    eprintln!("cgroup compile budget: {stats:?}");
    assert_eq!(stats.effective_memory_bytes, Some(2500 << 20));
    assert_eq!(stats.scratch_budget_bytes, 625 << 20);
    assert_eq!(
        (stats.max_workers, stats.graph_workers, stats.fork_helpers),
        (2, 2, 1)
    );
}
