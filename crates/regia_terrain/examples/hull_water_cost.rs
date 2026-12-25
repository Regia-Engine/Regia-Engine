// SPDX-License-Identifier: MPL-2.0
//! Prints nearest-rank p50 and p95 of one hull-water force call at 10, 100 and 500 hulls.
//! The host clock is not part of the deterministic step.

fn main() {
    for count in [10_usize, 100, 500] {
        let (p50, p95) = regia_terrain::water_body::hull_force_cost_ns(count, 31);
        println!("hulls={count} samples=31 p50_ns={p50} p95_ns={p95}");
    }
}
