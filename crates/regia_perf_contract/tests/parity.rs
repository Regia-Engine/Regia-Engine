// SPDX-License-Identifier: MPL-2.0
//! Every service's parallel run matches its serial reference bit for bit, at both contract
//! shapes and at two chunkings (one chunk per worker of a 1-worker split, and a 4-worker split).

use regia_perf_contract::{RunOptions, Service, Shape, run};

fn pool() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(4),
        ..Default::default()
    });
}

#[test]
fn every_service_matches_its_serial_reference() {
    pool();
    for units in [200, 400] {
        let shape = Shape::for_units(units);
        for workers in [1, 4] {
            let options = RunOptions {
                ticks: 3,
                warmup: 2,
                workers,
                seed: 0x5eed_c0de,
            };
            for service in Service::ALL {
                let row = run(service, &shape, options)
                    .unwrap_or_else(|e| panic!("{} at {units} units: {e}", service.id()));
                assert!(
                    row.parity,
                    "{} at {units} units, {workers} workers: first mismatch at tick {:?}",
                    service.id(),
                    row.first_mismatch
                );
                assert!(row.items > 0, "{} submitted no work", service.id());
            }
        }
    }
}

#[test]
fn service_ids_round_trip() {
    for service in Service::ALL {
        assert_eq!(Service::from_id(service.id()), Some(service));
    }
    assert_eq!(Service::from_id("nope"), None);
}

#[test]
fn another_seed_changes_the_workload() {
    pool();
    let shape = Shape::for_units(200);
    for service in Service::ALL {
        let mut a = service.build(&shape, 1).unwrap_or_else(|e| panic!("{e}"));
        let mut b = service.build(&shape, 2).unwrap_or_else(|e| panic!("{e}"));
        let da = a
            .step(0, regia_perf_contract::Exec::Serial)
            .unwrap_or_else(|e| panic!("{e}"));
        let db = b
            .step(0, regia_perf_contract::Exec::Serial)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(da, db, "{} ignores its seed", service.id());
    }
}
