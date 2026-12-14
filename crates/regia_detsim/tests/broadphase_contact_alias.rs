// SPDX-License-Identifier: MPL-2.0
//! The old name of the broadphase's contact still resolves through the `regia_detsim` path.
//!
//! The deprecated alias preserves struct literals, patterns, field access and visitor bounds.
//! Both names denote the same type, so contacts cross either API without conversion.

use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, DetBroadphase};

#[test]
fn the_old_contact_name_resolves_through_the_detsim_path() {
    // Naming the deprecated alias verifies compatibility with existing callers.
    #[allow(deprecated)]
    let contact: regia_detsim::broadphase::Contact = regia_detsim::broadphase::Contact {
        a: 0,
        b: 1,
        dx: 3.0,
        dz: 0.0,
        dist_sq: 9.0,
        min_dist: 2.0,
    };
    assert_eq!(
        (contact.a, contact.b, contact.dx, contact.dist_sq),
        (0, 1, 3.0, 9.0)
    );

    // A host's visitor written against the old name: its parameter has the alias's type.
    #[allow(deprecated)]
    fn visitor(_: &mut [BroadBody], c: regia_detsim::broadphase::Contact) -> (usize, usize) {
        (c.a, c.b)
    }

    #[allow(deprecated)]
    let regia_detsim::broadphase::Contact {
        a,
        b,
        dx,
        dz,
        dist_sq,
        min_dist,
    } = contact;
    assert_eq!((a, b, dx, dz, dist_sq, min_dist), (0, 1, 3.0, 0.0, 9.0, 2.0));
    let same_type: regia_detsim::broadphase::DiscContact = contact;
    assert_eq!(same_type.min_dist, min_dist);

    #[allow(deprecated)]
    fn visit_with_old_bound<F>(bodies: &mut [BroadBody], mut visit: F)
    where
        F: FnMut(&mut [BroadBody], regia_detsim::broadphase::Contact),
    {
        DetBroadphase::new(BroadphaseConfig::default()).for_each_contact(bodies, &mut visit);
    }

    let mut bodies = vec![
        BroadBody::new([0.0, 0.0, 0.0], 1.0, [-1.0, 2.0]),
        BroadBody::new([1.5, 0.0, 0.0], 1.0, [-1.0, 2.0]),
        BroadBody::new([9.0, 0.0, 0.0], 1.0, [-1.0, 2.0]),
    ];
    let mut seen = Vec::new();
    DetBroadphase::new(BroadphaseConfig::default())
        .for_each_contact(&mut bodies, |bodies, c| seen.push(visitor(bodies, c)));
    assert_eq!(seen, vec![(0, 1)]);
    let mut through_bound = Vec::new();
    visit_with_old_bound(&mut bodies, |bodies, c| through_bound.push(visitor(bodies, c)));
    assert_eq!(through_bound, seen);
}
