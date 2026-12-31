// SPDX-License-Identifier: MPL-2.0
// Tests of the path-request queue (ADR-8295).

use std::sync::Arc;

use regia_detsim::golden::scenarios::SplitMix64;

use super::*;
use crate::grid::{GridSettings, NavStatic, Stamp};

/// A partner game's canvas (256 x 256 cells of 5 m) with a closed wall that has two gaps and a few discs.
fn canvas() -> NavGrid {
    let stat = Arc::new(NavStatic::build(None, Arc::new(GridSettings::default())).expect("static"));
    let (w, h) = (stat.width, stat.height);
    let mut closed = vec![0u8; w * h];
    for z in 0..h {
        if !(40..46).contains(&z) && !(200..204).contains(&z) {
            closed[z * w + 128] = 1;
        }
    }
    let mut grid = NavGrid::with_closed_cells(stat, closed).expect("grid");
    grid.sync_stamps(vec![
        (1, Stamp::from_world(-200.0, 100.0, 20.0)),
        (2, Stamp::from_world(250.0, -300.0, 35.0)),
        (3, Stamp::from_world(-400.0, -50.0, 15.0)),
    ]);
    grid
}

fn point(rng: &mut SplitMix64) -> [f32; 2] {
    [rng.signed() * 620.0, rng.signed() * 620.0]
}

fn plan_digest(plan: Option<&Plan>) -> Vec<u64> {
    match plan {
        None => vec![u64::MAX],
        Some(p) => {
            let mut v = vec![p.kind as u64, u64::from(p.snapped), u64::from(p.fine_expansions)];
            v.extend(p.cells.iter().map(|c| u64::from(*c)));
            v.extend(
                p.waypoints
                    .iter()
                    .flat_map(|w| [u64::from(w[0].to_bits()), u64::from(w[1].to_bits())]),
            );
            v
        }
    }
}

/// ADR-8295 acceptance: requests are served in `(submit tick, unit id)` order, never by arrival
/// order, and each serve stops once its budget is spent (the last request may overrun it) and
/// serves at least one.
#[test]
fn requests_are_served_in_submit_then_id_order_within_budget() {
    let grid = canvas();
    let budget = 900i64;
    let mut queue = PathRequests::new(RequestSettings {
        tick_budget: Some(budget),
        share_routes: true,
    });
    let mut scratch = Scratch::default();
    let mut rng = SplitMix64::new(0x5eed_0001);
    let mut submitted = 0u32;
    let mut results: Vec<PathResult> = Vec::new();
    for tick in 0..400u64 {
        if tick >= 12 && queue.pending() == 0 {
            break;
        }
        assert_eq!(queue.tick(), tick);
        if tick < 12 {
            // Units arrive out of id order.
            for _ in 0..6 {
                let unit = (rng.next_u64() % 500) as u32;
                let (from, to) = (point(&mut rng), point(&mut rng));
                let t = queue.request(unit, from, to, Profile((rng.next_u64() % 5) as u8));
                assert!(matches!(queue.poll(t), Poll::Pending { submit_tick } if submit_tick == tick));
                submitted += 1;
            }
        }
        let before = queue.pending();
        queue.serve(&grid, &mut scratch);
        let mut now = queue.drain_ready();
        now.sort_by_key(|r| r.seq);
        let last = queue.last_tick();
        assert_eq!(last.served as usize, now.len());
        if before > 0 {
            assert!(
                !now.is_empty(),
                "tick {tick}: a positive budget serves at least one"
            );
        }
        let spent: i64 = now.iter().map(PathResult::work).sum();
        if let Some(final_one) = now.last() {
            // Budget was left before the last request of the tick.
            assert!(
                spent - final_one.work() < budget,
                "tick {tick}: served past the budget"
            );
        }
        if queue.pending() > 0 {
            assert!(spent >= budget, "tick {tick}: carried requests with budget left");
        }
        assert_eq!(last.carried as usize, queue.pending());
        assert_eq!(last.work as i64, spent);
        results.extend(now);
    }
    assert_eq!(queue.pending(), 0);
    assert_eq!(results.len() as u32, submitted);
    for pair in results.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        assert!(a.seq < b.seq);
        assert!(
            (a.submit_tick, a.unit, a.ticket) < (b.submit_tick, b.unit, b.ticket),
            "served out of order: {:?} before {:?}",
            (a.submit_tick, a.unit),
            (b.submit_tick, b.unit)
        );
    }
    let c = queue.counters();
    assert_eq!(c.requests, u64::from(submitted));
    assert_eq!(c.served, u64::from(submitted));
    assert!(c.carried > 0, "a 900 budget carries work: {c:?}");
    assert!(results.iter().any(|r| r.waited() > 0));
    assert!(c.expansions > 0 && c.work >= c.expansions);
}

/// ADR-8295 acceptance: with 1,000 requests in one tick and later arrivals, no request waits more
/// than `floor(work ahead of it / budget)` ticks, where the work ahead is what the requests served
/// before it spent from its submit tick on; and every request is served.
#[test]
fn no_request_waits_longer_than_the_bound() {
    let grid = canvas();
    let mut queue = PathRequests::new(RequestSettings::for_grid(&grid));
    assert_eq!(queue.settings().tick_budget, Some(search::PATH_TICK_BUDGET));
    let budget = search::PATH_TICK_BUDGET;
    let mut scratch = Scratch::default();
    let mut rng = SplitMix64::new(0x5eed_1000);
    for unit in 0..1000u32 {
        let (from, to) = (point(&mut rng), point(&mut rng));
        queue.request(unit, from, to, Profile::HOVER);
    }
    let mut results: Vec<PathResult> = Vec::new();
    let mut ticks = 0u64;
    while queue.pending() > 0 || ticks < 30 {
        if ticks % 3 == 1 && ticks < 30 {
            // Later arrivals queue behind everything already waiting.
            for k in 0..20u32 {
                let (from, to) = (point(&mut rng), point(&mut rng));
                queue.request(2000 + k, from, to, Profile::FOOT);
            }
        }
        queue.serve(&grid, &mut scratch);
        results.extend(queue.drain_ready());
        ticks += 1;
        assert!(ticks < 10_000, "the queue drains");
    }
    results.sort_by_key(|r| r.seq);
    assert_eq!(results.len(), 1000 + 10 * 20);
    let mut worst = 0u64;
    for (i, r) in results.iter().enumerate() {
        let ahead: i64 = results[..i]
            .iter()
            .filter(|o| o.served_tick >= r.submit_tick)
            .map(PathResult::work)
            .sum();
        let bound = queue.wait_bound(ahead).expect("a positive budget has a bound");
        assert!(
            r.waited() <= bound,
            "request {} waited {} ticks, bound {bound} ({ahead} work ahead, budget {budget})",
            r.unit,
            r.waited()
        );
        worst = worst.max(r.waited());
    }
    assert!(worst > 0, "1,000 requests do not fit one tick");
    println!("1,000 requests on 256 x 256: {ticks} ticks, worst wait {worst}");
}

/// ADR-8295 acceptance: identical requests in one tick share one coarse route (one coarse search,
/// the rest counted as cache hits) and get the plan a lone request gets; without sharing every
/// request searches.
#[test]
fn same_tick_identical_requests_share_one_route() {
    let grid = canvas();
    let (from, to) = ([-500.0, -400.0], [500.0, 450.0]);
    let lone = search::plan(&grid, &mut Scratch::default(), Profile::HOVER, from, to).expect("route");
    assert!(lone.coarse_expansions > 0, "the route crosses many regions");
    for share in [true, false] {
        let mut queue = PathRequests::new(RequestSettings {
            tick_budget: None,
            share_routes: share,
        });
        let mut scratch = Scratch::default();
        for unit in (0..20u32).rev() {
            queue.request(unit, from, to, Profile::HOVER);
        }
        // A different region pair does not share.
        queue.request(99, [0.0, -600.0], [-600.0, 600.0], Profile::HOVER);
        queue.serve(&grid, &mut scratch);
        let last = queue.last_tick();
        assert_eq!(last.served, 21);
        let results = queue.drain_ready();
        if share {
            assert_eq!(last.cache_hits, 19, "{last:?}");
            assert_eq!(results.iter().filter(|r| r.shared_route).count(), 19);
        } else {
            assert_eq!(last.cache_hits, 0);
        }
        for r in results.iter().filter(|r| r.unit < 20) {
            let p = r.plan.as_ref().expect("plan");
            assert_eq!(p.waypoints, lone.waypoints, "unit {}", r.unit);
            assert_eq!(p.cells, lone.cells);
            assert_eq!(p.kind, lone.kind);
            let coarse = if r.shared_route { 0 } else { lone.coarse_expansions };
            assert_eq!(p.coarse_expansions, coarse);
        }
        let other = results.iter().find(|r| r.unit == 99).expect("unit 99");
        assert!(!other.shared_route);
        let searches = results.iter().filter(|r| !r.shared_route).count();
        assert_eq!(searches, if share { 2 } else { 21 });
    }
    // The cache outlives a serve while the grid generation holds, and a new generation (a stamp
    // moved) empties it.
    let mut grid = grid;
    let mut queue = PathRequests::new(RequestSettings::default());
    let mut scratch = Scratch::default();
    queue.request(1, from, to, Profile::HOVER);
    queue.serve(&grid, &mut scratch);
    queue.request(2, from, to, Profile::HOVER);
    queue.serve(&grid, &mut scratch);
    assert_eq!(queue.counters().cache_hits, 1, "same generation, next tick");
    let mut stamps = grid.stamps().to_vec();
    stamps.push((77, Stamp::from_world(600.0, 600.0, 5.0)));
    grid.sync_stamps(stamps);
    queue.request(3, from, to, Profile::HOVER);
    queue.serve(&grid, &mut scratch);
    assert_eq!(queue.counters().cache_hits, 1, "a new generation searches again");
    let last = queue
        .drain_ready()
        .into_iter()
        .find(|r| r.unit == 3)
        .expect("unit 3");
    assert!(!last.shared_route);
}

/// Without sharing, a served request is bit for bit the direct [`search::plan`] call, at the
/// default cluster and at 16; with sharing, requests whose key no earlier request used are too.
#[test]
fn served_requests_equal_direct_plans() {
    for k in [8usize, 16] {
        let base = canvas();
        let grid = if k == 8 {
            base
        } else {
            let s = Arc::new(GridSettings {
                cluster_cells: k,
                ..GridSettings::default()
            });
            let stat = Arc::new(NavStatic::build(None, s).expect("static"));
            let mut g = NavGrid::with_closed_cells(stat, base.closed.to_vec()).expect("grid");
            g.sync_stamps(base.stamps().to_vec());
            g
        };
        let mut queue = PathRequests::new(RequestSettings {
            tick_budget: Some(3000),
            share_routes: false,
        });
        let (mut qs, mut ds) = (Scratch::default(), Scratch::default());
        let mut rng = SplitMix64::new(0x5eed_00d1 + k as u64);
        let mut asked = Vec::new();
        for unit in 0..60u32 {
            let (from, to) = (point(&mut rng), point(&mut rng));
            let profile = Profile((rng.next_u64() % 5) as u8);
            let t = queue.request(unit, from, to, profile);
            asked.push((t, from, to, profile));
        }
        while queue.pending() > 0 {
            queue.serve(&grid, &mut qs);
        }
        for (t, from, to, profile) in asked {
            let Poll::Ready(r) = queue.poll(t) else {
                panic!("served");
            };
            let direct = search::plan(&grid, &mut ds, profile, from, to);
            assert_eq!(
                plan_digest(r.plan.as_ref()),
                plan_digest(direct.as_ref()),
                "k {k}"
            );
            assert!(matches!(queue.poll(t), Poll::Unknown), "handed over once");
        }
    }
}

/// Cancel drops a queued request (it is never served) or an unread result; unknown tickets stay
/// unknown.
#[test]
fn cancel_and_poll_follow_the_ticket() {
    let grid = canvas();
    let mut queue = PathRequests::new(RequestSettings::default());
    let mut scratch = Scratch::default();
    let a = queue.request(5, [0.0, 0.0], [100.0, 0.0], Profile::HOVER);
    let b = queue.request(6, [0.0, 0.0], [-100.0, 0.0], Profile::HOVER);
    assert!(queue.cancel(a));
    assert!(!queue.cancel(a));
    assert!(matches!(queue.poll(a), Poll::Unknown));
    assert!(matches!(queue.poll(Ticket(999)), Poll::Unknown));
    queue.serve(&grid, &mut scratch);
    assert_eq!(queue.ready(), 1);
    assert_eq!(queue.counters().cancelled, 1);
    assert_eq!(queue.counters().served, 1);
    let c = queue.request(7, [0.0, 0.0], [0.0, 90.0], Profile::FOOT);
    queue.serve(&grid, &mut scratch);
    assert!(queue.cancel(c), "an unread result can be dropped");
    match queue.poll(b) {
        Poll::Ready(r) => {
            assert_eq!(r.kind(), Some(PlanKind::Full));
            assert_eq!(r.unit, 6);
            assert_eq!(r.waited(), 0);
        }
        other => panic!("{other:?}"),
    }
    // A request with no free cell anywhere near its start has no plan.
    let stat = Arc::new(NavStatic::build(None, Arc::new(GridSettings::default())).expect("static"));
    let shut = NavGrid::with_closed_cells(stat, vec![1; 256 * 256]).expect("grid");
    let d = queue.request(8, [0.0, 0.0], [10.0, 0.0], Profile::HOVER);
    queue.serve(&shut, &mut scratch);
    match queue.poll(d) {
        Poll::Ready(r) => {
            assert_eq!(r.kind(), None);
            assert_eq!(r.work(), NO_PLAN_WORK);
        }
        other => panic!("{other:?}"),
    }
}

/// A seeded queue run (moving obstacles, a request stream, the budget on): the queue's state hash
/// per tick folded into one value, pinned on every architecture (ADR-8012 A-4).
fn queue_run() -> (u64, RequestCounters) {
    let mut grid = canvas();
    // A budget that keeps up with the stream (the backlog drains), so same-tick duplicates meet in
    // one serve.
    let mut queue = PathRequests::new(RequestSettings {
        tick_budget: Some(40_000),
        share_routes: true,
    });
    let mut scratch = Scratch::default();
    let mut rng = SplitMix64::new(0x5eed_8295);
    let mut fold = 0xcbf2_9ce4_8422_2325u64;
    for tick in 0..120u32 {
        let mut stamps = vec![(1, Stamp::from_world(-200.0, 100.0, 20.0))];
        // The obstacle moves every fourth tick: between moves the grid generation holds and routes are
        // shared across serves.
        stamps.push((9, Stamp::from_world(-300.0 + (tick / 4) as f32 * 20.0, 0.0, 25.0)));
        grid.sync_stamps(stamps);
        for _ in 0..(rng.next_u64() % 4) {
            let unit = (rng.next_u64() % 400) as u32;
            let (from, to) = (point(&mut rng), point(&mut rng));
            queue.request(unit, from, to, Profile((rng.next_u64() % 5) as u8));
        }
        if tick % 7 == 3 {
            // Same-tick duplicates share routes.
            for unit in 500..510 {
                queue.request(unit, [-550.0, -550.0], [550.0, 500.0], Profile::FOOT);
            }
        }
        queue.serve(&grid, &mut scratch);
        fold = (fold ^ queue.state_hash()).wrapping_mul(0x100_0000_01b3);
        if tick % 5 == 0 {
            queue.drain_ready();
        }
    }
    (fold, queue.counters())
}

/// The queue's bits, pinned: the same value on x86-64 and aarch64, and on two runs.
#[test]
fn request_queue_pinned_on_every_arch() {
    let (a, counters) = queue_run();
    let (b, _) = queue_run();
    assert_eq!(a, b, "two runs agree");
    println!("queue fold {a:#018x} counters {counters:?}");
    assert!(counters.cache_hits >= 9, "{counters:?}");
    assert!(counters.carried > 0, "{counters:?}");
    assert!(
        counters.served * 10 >= counters.requests * 9,
        "the backlog drains: {counters:?}"
    );
    assert_eq!(a, PINNED_QUEUE, "the queue's results moved");
}

/// Recorded on x86-64 Windows (Rust 1.99.1) and checked on x86-64 Linux (Rust 1.99.0).
const PINNED_QUEUE: u64 = 0xde82_14d8_ac07_fcc3;

/// KI-WD-031: a localized cost overlay update followed by `PathRequests::serve` must only repair
/// the dirty cluster neighborhood in the queue's `RegionGraph`, not all clusters.
#[test]
fn kib_nav_request_layers_queue_local_overlay_repairs_only_dirty_region() {
    let mut grid = canvas();
    let mut queue = PathRequests::new(RequestSettings::default());
    let mut scratch = Scratch::default();
    queue.request(1, [-500.0, -400.0], [500.0, 450.0], Profile::HOVER);
    queue.serve(&grid, &mut scratch);

    let n = grid.width() * grid.height();
    let cell = grid.index(20, 20);
    let mut cells = vec![0u16; n];
    cells[cell as usize] = 300;
    grid.set_overlay(Some(Arc::new(crate::grid::CostOverlay {
        profiles: crate::grid::ProfileMask::of(&[Profile::HOVER]),
        cells,
    })))
    .expect("overlay");

    queue.request(2, [-500.0, -400.0], [500.0, 450.0], Profile::HOVER);
    queue.serve(&grid, &mut scratch);
    let repairs = queue.last_tick().graph_repairs;
    assert!(
        repairs <= 5,
        "queue region-graph sync should only repair the dirty cluster and its 4 neighbors, got {repairs}"
    );
}

/// A cross-layer query held to the preset tunnel size limit.
fn tunnel_query(from: [f32; 2], to: [f32; 2], profile: Profile) -> LayeredQuery {
    LayeredQuery::new(from, to, profile).with_size_limit(crate::layer::PRESET_TUNNEL_SIZE_LIMIT)
}

/// Build a flat 256 x 256 grid split north-south by a long barrier at x = 0 (open only far north
/// and far south) with a straight tunnel underneath crossing x = 0 along z = 0.
fn layered_tunnel_world() -> (NavGrid, TunnelLayer) {
    use regia_world_geom::compat::layout::{
        LAYOUT_VERSION, Opening, Passage, PassageKind, SAMPLE_STEP_M, TunnelLayout,
    };
    use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
    use regia_world_geom::compat::state::MapTunnels;

    let terrain = TerrainSampler::new(HeightGrid::square(256, vec![0; 256 * 256]).expect("grid"), 1280.0)
        .with_zero_counts(0);
    let layout = TunnelLayout {
        map_id: "layered_queue_world".into(),
        version: LAYOUT_VERSION,
        sample_step_m: SAMPLE_STEP_M,
        passages: vec![
            Passage {
                id: "ramp_w".into(),
                kind: PassageKind::Ramp,
                width_m: 16.0,
                ceiling_m: 8.0,
                points: vec![[-80.0, -20.0, 0.0], [-140.0, 0.0, 0.0]],
            },
            Passage {
                id: "tube".into(),
                kind: PassageKind::Tube,
                width_m: 16.0,
                ceiling_m: 8.0,
                points: vec![[-80.0, -20.0, 0.0], [80.0, -20.0, 0.0]],
            },
            Passage {
                id: "ramp_e".into(),
                kind: PassageKind::Ramp,
                width_m: 16.0,
                ceiling_m: 8.0,
                points: vec![[80.0, -20.0, 0.0], [140.0, 0.0, 0.0]],
            },
        ],
        openings: vec![
            Opening {
                id: "west".into(),
                kind: "portal".into(),
                ramp: "ramp_w".into(),
                top: [-140.0, 0.0, 0.0],
            },
            Opening {
                id: "east".into(),
                kind: "portal".into(),
                ramp: "ramp_e".into(),
                top: [140.0, 0.0, 0.0],
            },
        ],
        junctions: Vec::new(),
        crawlways: Vec::new(),
    };
    let sampled = layout.sample(Some(&terrain));
    let map = MapTunnels { layout, sampled };
    let stat = Arc::new(
        NavStatic::build(Some(&terrain), Arc::new(GridSettings::hover_ground_jet())).expect("static"),
    );
    let (layer, mut cut) = TunnelLayer::build(&map, &stat);
    // Close a long surface wall down the middle (z in 10..246) so the tunnel is the short route.
    let w = stat.width;
    for z in 10..246 {
        cut[z * w + 128] = 1;
    }
    let grid = NavGrid::with_closed_cells(stat, cut).expect("grid");
    (grid, layer)
}

/// KI-WD-031: `PathRequests::request_layered` and `serve_layered` plan cross-layer routes
/// (surface-via-tunnel, underground-to-surface, surface-to-underground), enforce size limits,
/// match `search::plan_layered` bit-for-bit, share layered coarse routes per `tunnel_pct`,
/// invalidate cleanly on `TunnelLayer::set_closed` with zero `RegionGraph` rebuilds, and only
/// repair dirty clusters on localized overlay updates.
#[test]
fn kib_nav_request_layers_cross_layer_requests_cache_and_invalidation() {
    let (mut grid, layer) = layered_tunnel_world();
    let from = [-220.0, 0.0];
    let to = [220.0, 0.0];

    // Find a mid-tube tunnel node for underground-endpoint tests.
    let mid_node = layer
        .nodes
        .iter()
        .enumerate()
        .find(|(_, n)| !n.ramp && n.x.abs() < 10.0)
        .map(|(i, _)| i as u32)
        .expect("mid-tube node");
    let mid_xz = [layer.nodes[mid_node as usize].x, layer.nodes[mid_node as usize].z];

    // 1. Direct bit-equality with `search::plan_layered` (share_routes: false).
    let mut no_share = PathRequests::new(RequestSettings {
        tick_budget: None,
        share_routes: false,
    });
    let t_surf_via_tunnel = no_share.request_layered(1, tunnel_query(from, to, Profile::HOVER));
    let t_large_surface = no_share.request_layered(2, tunnel_query(from, to, Profile::HOVER_LARGE));
    let t_under_to_surf = no_share.request_layered(
        3,
        tunnel_query(mid_xz, to, Profile::HOVER).with_tunnels(Some(mid_node), None),
    );
    let t_surf_to_under = no_share.request_layered(
        4,
        tunnel_query(from, mid_xz, Profile::HOVER).with_tunnels(None, Some(mid_node)),
    );
    let t_plain_surface = no_share.request(5, from, to, Profile::HOVER);

    let mut q_scratch = Scratch::default();
    let mut d_scratch = Scratch::default();
    no_share.serve_layered(&grid, Some(&layer), &mut q_scratch);

    let Poll::Ready(r_svt) = no_share.poll(t_surf_via_tunnel) else {
        panic!("ready");
    };
    let direct_svt = search::plan_layered(
        &grid,
        Some(&layer),
        &mut d_scratch,
        Profile::HOVER,
        from,
        None,
        to,
        None,
        TUNNEL_COST_PCT,
    );
    assert_eq!(plan_digest(r_svt.plan.as_ref()), plan_digest(direct_svt.as_ref()));
    assert!(
        r_svt.plan.as_ref().expect("plan").layers.iter().any(|u| *u),
        "eligible hover profile routes underground through the tunnel"
    );

    let Poll::Ready(r_large) = no_share.poll(t_large_surface) else {
        panic!("ready");
    };
    assert!(
        r_large.plan.as_ref().expect("plan").layers.iter().all(|u| !*u),
        "large hull past PRESET_TUNNEL_SIZE_LIMIT stays on the surface"
    );

    let Poll::Ready(r_u2s) = no_share.poll(t_under_to_surf) else {
        panic!("ready");
    };
    let direct_u2s = search::plan_layered(
        &grid,
        Some(&layer),
        &mut d_scratch,
        Profile::HOVER,
        mid_xz,
        Some(mid_node),
        to,
        None,
        TUNNEL_COST_PCT,
    );
    assert_eq!(plan_digest(r_u2s.plan.as_ref()), plan_digest(direct_u2s.as_ref()));
    let u2s_plan = r_u2s.plan.as_ref().expect("u2s plan");
    assert_eq!(u2s_plan.layers.first(), Some(&true));
    assert_eq!(u2s_plan.layers.last(), Some(&false));

    let Poll::Ready(r_s2u) = no_share.poll(t_surf_to_under) else {
        panic!("ready");
    };
    let direct_s2u = search::plan_layered(
        &grid,
        Some(&layer),
        &mut d_scratch,
        Profile::HOVER,
        from,
        None,
        mid_xz,
        Some(mid_node),
        TUNNEL_COST_PCT,
    );
    assert_eq!(plan_digest(r_s2u.plan.as_ref()), plan_digest(direct_s2u.as_ref()));
    let s2u_plan = r_s2u.plan.as_ref().expect("s2u plan");
    assert_eq!(s2u_plan.layers.first(), Some(&false));
    assert_eq!(s2u_plan.layers.last(), Some(&true));

    let Poll::Ready(r_plain) = no_share.poll(t_plain_surface) else {
        panic!("ready");
    };
    assert!(
        r_plain
            .plan
            .as_ref()
            .expect("plain surface plan")
            .layers
            .iter()
            .all(|u| !*u),
        "plain surface request never uses the tunnel layer"
    );

    // 2. Layered route sharing, distinct `tunnel_pct` separation, and closed-set invalidation.
    let mut queue = PathRequests::new(RequestSettings {
        tick_budget: None,
        share_routes: true,
    });
    let a = queue.request_layered(10, tunnel_query(from, to, Profile::HOVER));
    let b = queue.request_layered(11, tunnel_query(from, to, Profile::HOVER));
    let flank = queue.request_layered(
        12,
        tunnel_query(from, to, Profile::HOVER).with_tunnel_pct(crate::layer::FLANK_COST_PCT),
    );
    queue.serve_layered(&grid, Some(&layer), &mut q_scratch);
    let Poll::Ready(ra) = queue.poll(a) else {
        panic!("ready");
    };
    let Poll::Ready(rb) = queue.poll(b) else {
        panic!("ready");
    };
    let Poll::Ready(rf) = queue.poll(flank) else {
        panic!("ready");
    };
    assert!(!ra.shared_route);
    assert!(rb.shared_route, "identical layered request reuses coarse route");
    assert!(
        !rf.shared_route,
        "different tunnel_pct must not reuse another pct's cached coarse route"
    );

    // Next tick with unchanged grid and layer: still a cache hit, zero graph repairs.
    let c = queue.request_layered(13, tunnel_query(from, to, Profile::HOVER));
    queue.serve_layered(&grid, Some(&layer), &mut q_scratch);
    assert_eq!(queue.last_tick().graph_repairs, 0);
    let Poll::Ready(rc) = queue.poll(c) else {
        panic!("ready");
    };
    assert!(rc.shared_route);

    // Close the mid-tube node: invalidates layered cache with ZERO grid graph repairs!
    let open_hash = layer.bits_hash();
    layer.set_closed(vec![mid_node]);
    assert_ne!(layer.bits_hash(), open_hash);

    let collapsed = queue.request_layered(14, tunnel_query(from, to, Profile::HOVER));
    queue.serve_layered(&grid, Some(&layer), &mut q_scratch);
    assert_eq!(
        queue.last_tick().graph_repairs,
        0,
        "tunnel closure does not rebuild any surface RegionGraph cluster"
    );
    let Poll::Ready(r_col) = queue.poll(collapsed) else {
        panic!("ready");
    };
    assert!(!r_col.shared_route, "closed-set change invalidated layered cache");
    assert!(
        r_col
            .plan
            .as_ref()
            .expect("detour plan")
            .layers
            .iter()
            .all(|u| !*u),
        "collapsed tunnel forces surface detour around the barrier"
    );

    // Clear closure: routes return underground.
    layer.set_closed(Vec::new());
    let reopened = queue.request_layered(15, tunnel_query(from, to, Profile::HOVER));
    queue.serve_layered(&grid, Some(&layer), &mut q_scratch);
    assert_eq!(queue.last_tick().graph_repairs, 0);
    let Poll::Ready(r_open) = queue.poll(reopened) else {
        panic!("ready");
    };
    assert!(!r_open.shared_route);
    assert!(
        r_open
            .plan
            .as_ref()
            .expect("reopened plan")
            .layers
            .iter()
            .any(|u| *u),
        "cleared tunnel resumes underground routing"
    );

    // 3. Local overlay update on the layered grid only repairs dirty cluster neighborhood.
    let n = grid.width() * grid.height();
    let mut cells = vec![0u16; n];
    cells[grid.index(12, 12) as usize] = 400;
    grid.set_overlay_slot(
        2,
        Some(Arc::new(crate::grid::CostOverlay {
            profiles: crate::grid::ProfileMask::of(&[Profile::HOVER]),
            cells,
        })),
    )
    .expect("overlay");
    let after_ov = queue.request_layered(16, tunnel_query(from, to, Profile::HOVER));
    queue.serve_layered(&grid, Some(&layer), &mut q_scratch);
    assert!(
        queue.last_tick().graph_repairs <= 5,
        "local overlay on layered grid repaired {} clusters (expected <= 5)",
        queue.last_tick().graph_repairs
    );
    let Poll::Ready(r_ov) = queue.poll(after_ov) else {
        panic!("ready");
    };
    assert!(
        !r_ov.shared_route,
        "grid generation bump invalidated layered cache"
    );
    assert!(r_ov.plan.is_some());

    // 4. Determinism: two independent mixed surface+layered+budget-carry+closure runs agree bit-for-bit.
    let run_mixed = || {
        let (mut g, l) = layered_tunnel_world();
        let mut q = PathRequests::new(RequestSettings {
            tick_budget: Some(2500),
            share_routes: true,
        });
        let mut sc = Scratch::default();
        let mut fold = 0xcbf2_9ce4_8422_2325u64;
        for tick in 0..8u64 {
            if tick == 0 {
                q.request_layered(1, tunnel_query(from, to, Profile::HOVER));
                q.request(2, from, to, Profile::HOVER);
                q.request_layered(
                    3,
                    tunnel_query(mid_xz, to, Profile::HOVER).with_tunnels(Some(mid_node), None),
                );
            }
            if tick == 2 {
                l.set_closed(vec![mid_node]);
                q.request_layered(4, tunnel_query(from, to, Profile::HOVER));
            }
            if tick == 4 {
                l.set_closed(Vec::new());
                let mut ov = vec![0u16; g.width() * g.height()];
                ov[g.index(16, 16) as usize] = 200;
                g.set_overlay_slot(
                    1,
                    Some(Arc::new(crate::grid::CostOverlay {
                        profiles: crate::grid::ProfileMask::of(&[Profile::HOVER]),
                        cells: ov,
                    })),
                )
                .expect("overlay");
                q.request_layered(5, tunnel_query(from, to, Profile::HOVER));
            }
            q.serve_layered(&g, Some(&l), &mut sc);
            fold = (fold ^ q.state_hash()).wrapping_mul(0x100_0000_01b3);
        }
        (fold, q.counters())
    };
    let (h1, c1) = run_mixed();
    let (h2, c2) = run_mixed();
    assert_eq!(h1, h2, "mixed layered queue runs must be bit-identical");
    assert_eq!(c1, c2);
}

#[test]
fn rv2_layer_swap_invalidates_cached_routes_with_same_portals() {
    let (grid, mut layer) = layered_tunnel_world();
    let mut queue = PathRequests::new(RequestSettings {
        tick_budget: None,
        share_routes: true,
    });
    let mut scratch = Scratch::default();
    let query = tunnel_query([-220.0, 0.0], [220.0, 0.0], Profile::HOVER);
    let first = queue.request_layered(1, query);
    queue.serve_layered(&grid, Some(&layer), &mut scratch);
    let Poll::Ready(result) = queue.poll(first) else {
        panic!("initial route ready");
    };
    assert!(result.plan.expect("initial route").layers.contains(&true));

    for neighbors in &mut layer.adj {
        neighbors.clear();
    }
    let second = queue.request_layered(1, query);
    queue.serve_layered(&grid, Some(&layer), &mut scratch);
    let Poll::Ready(result) = queue.poll(second) else {
        panic!("updated route ready");
    };
    assert!(!result.shared_route, "the disconnected layer must miss the cache");
    assert!(!result.plan.expect("surface detour").layers.contains(&true));
    assert_eq!(queue.last_tick().graph_repairs, 0);
}

#[test]
fn rv2_maximum_overlays_can_route_across_a_long_corridor() {
    use crate::grid::{CostOverlay, MAX_OVERLAYS, ProfileMask};

    let stat = Arc::new(
        NavStatic::build(
            None,
            Arc::new(GridSettings {
                canvas_cells: [1100, 2],
                ..GridSettings::default()
            }),
        )
        .expect("static"),
    );
    let mut closed = vec![0; stat.width * stat.height];
    closed[stat.width..].fill(1);
    let mut grid = NavGrid::with_closed_cells(stat, closed).expect("grid");
    let overlay = Arc::new(CostOverlay {
        profiles: ProfileMask::NONE.with(Profile::HOVER),
        cells: vec![u16::MAX; grid.width() * grid.height()],
    });
    for id in 0..MAX_OVERLAYS {
        grid.set_overlay_slot(id as u32, Some(overlay.clone()))
            .expect("legal overlay");
    }
    let start = grid.index(0, 0);
    let goal = grid.index(grid.width() - 1, 0);
    let result = search::plan(
        &grid,
        &mut Scratch::default(),
        Profile::HOVER,
        grid.center(start),
        grid.center(goal),
    )
    .expect("route through the open row");
    assert_eq!(result.kind, PlanKind::Full);
    assert_eq!(result.cells.last(), Some(&goal));
}

#[test]
fn kib_nav_request_layers_cross_layer_requests_route_and_share_cache() {
    let (grid, tunnels) = crate::search::tests::tunnel_world();
    let from = [-250.0, 0.0];
    let to = [250.0, 0.0];
    let direct_tunnel = search::plan_layered(
        &grid,
        Some(&tunnels),
        &mut Scratch::default(),
        Profile::HOVER,
        from,
        None,
        to,
        None,
        TUNNEL_COST_PCT,
    )
    .expect("direct layered route");
    assert_eq!(direct_tunnel.kind, PlanKind::Full);
    assert!(direct_tunnel.layers.iter().any(|u| *u));

    let direct_surface =
        search::plan(&grid, &mut Scratch::default(), Profile::HOVER, from, to).expect("direct surface route");
    assert!(!direct_surface.layers.iter().any(|u| *u));

    let mut queue = PathRequests::new(RequestSettings {
        tick_budget: None,
        share_routes: true,
    });
    let mut scratch = Scratch::default();

    // Mix surface-only, layered hover (fits tunnel), layered large (exceeds size_limit), and
    // duplicate layered hover (must hit the layered coarse cache).
    let t_surf = queue.request(1, from, to, Profile::HOVER);
    let t_layer_1 = queue.request_layered(
        2,
        LayeredQuery::new(from, to, Profile::HOVER).with_size_limit(crate::layer::PRESET_TUNNEL_SIZE_LIMIT),
    );
    let t_layer_2 = queue.request_layered(
        3,
        LayeredQuery::new(from, to, Profile::HOVER).with_size_limit(crate::layer::PRESET_TUNNEL_SIZE_LIMIT),
    );
    let t_large = queue.request_layered(
        4,
        LayeredQuery::new(from, to, Profile::HOVER_LARGE)
            .with_size_limit(crate::layer::PRESET_TUNNEL_SIZE_LIMIT),
    );

    queue.serve_layered(&grid, Some(&tunnels), &mut scratch);

    let Poll::Ready(r_surf) = queue.poll(t_surf) else {
        panic!("surface result");
    };
    let Poll::Ready(r_l1) = queue.poll(t_layer_1) else {
        panic!("layered 1 result");
    };
    let Poll::Ready(r_l2) = queue.poll(t_layer_2) else {
        panic!("layered 2 result");
    };
    let Poll::Ready(r_large) = queue.poll(t_large) else {
        panic!("large result");
    };

    assert_eq!(
        plan_digest(r_surf.plan.as_ref()),
        plan_digest(Some(&direct_surface)),
        "surface request stays on surface and matches direct plan"
    );
    assert_eq!(
        plan_digest(r_l1.plan.as_ref()),
        plan_digest(Some(&direct_tunnel)),
        "layered request matches direct plan_layered bit for bit"
    );
    assert!(!r_l1.shared_route);
    assert!(
        r_l2.shared_route,
        "second identical layered request shares coarse route"
    );
    assert_eq!(plan_digest(r_l2.plan.as_ref()), plan_digest(Some(&direct_tunnel)));
    let large_plan = r_large.plan.as_ref().expect("large hull plan");
    assert!(
        !large_plan.layers.iter().any(|u| *u),
        "size_limit keeps large hull out of tunnels"
    );

    // Closing a tunnel node invalidates the layered cache on the next serve.
    let all_nodes: Vec<u32> = (0..tunnels.len() as u32).collect();
    tunnels.set_closed(all_nodes);
    let t_closed = queue.request_layered(
        5,
        LayeredQuery::new(from, to, Profile::HOVER).with_size_limit(crate::layer::PRESET_TUNNEL_SIZE_LIMIT),
    );
    queue.serve_layered(&grid, Some(&tunnels), &mut scratch);
    let Poll::Ready(r_closed) = queue.poll(t_closed) else {
        panic!("closed result");
    };
    assert!(
        !r_closed.shared_route,
        "closing tunnel nodes invalidates layered route cache"
    );
    assert!(
        !r_closed
            .plan
            .as_ref()
            .expect("detour plan")
            .layers
            .iter()
            .any(|u| *u),
        "closed tunnel forces surface detour"
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "ADR-16508: test thread verifies layered PathRequests determinism across threads"
)]
fn kib_nav_request_layers_queue_determinism_across_threads() {
    let run = || {
        let (grid, tunnels) = crate::search::tests::tunnel_world();
        let mut queue = PathRequests::new(RequestSettings {
            tick_budget: Some(25_000),
            share_routes: true,
        });
        let mut scratch = Scratch::default();
        queue.request_layered(10, LayeredQuery::new([-250.0, 0.0], [250.0, 0.0], Profile::HOVER));
        queue.request_layered(
            2,
            LayeredQuery::new([-250.0, 20.0], [250.0, -20.0], Profile::HOVER)
                .with_tunnel_pct(crate::layer::FLANK_COST_PCT),
        );
        queue.request(5, [-250.0, 0.0], [250.0, 0.0], Profile::HOVER);
        queue.serve_layered(&grid, Some(&tunnels), &mut scratch);
        let h1 = queue.state_hash();
        let results: Vec<Vec<u64>> = queue
            .drain_ready()
            .into_iter()
            .map(|r| plan_digest(r.plan.as_ref()))
            .collect();
        (h1, results)
    };
    let a = run();
    // det-scan: allow(thread_spawn): test-only thread verifies determinism across threads (ADR-16508)
    let b = std::thread::spawn(run).join().expect("join");
    assert_eq!(a, b);
}
