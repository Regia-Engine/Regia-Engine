// SPDX-License-Identifier: MIT-0
//! The crew's clothes: they stay on walking and falling characters, two runs are equal, and the budget and the
//! distance move garments to a cheaper level with a message.

use physics_lab::crew::{CrewConfig, FALLS, run_crew};
use regia_framework::cloth::garment::level::{DISTANCE, PARTICLE_BUDGET};
use regia_physics::cloth::preview::GarmentLevel;

#[test]
fn the_crew_keeps_its_clothes_on_and_two_runs_are_equal() {
    let config = CrewConfig::default();
    let report = run_crew(&config).expect("first run");
    println!("{report:#?}");
    assert_eq!(report, run_crew(&config).expect("second run"), "two runs differ");
    assert_eq!(report.members.len(), config.members);
    let last = config.members - 1;
    for (member, clothes) in report.members.iter().enumerate() {
        assert_eq!(clothes.faults, 0, "member {member}");
        assert!(clothes.stray < 0.6, "member {member}: {}", clothes.stray);
        assert!(clothes.travel > 0.2, "member {member}: {}", clothes.travel);
        let level = if member == last {
            GarmentLevel::Skinned
        } else {
            GarmentLevel::XpbdLod
        };
        assert_eq!(clothes.level, level, "member {member}");
    }
    assert_eq!(report.members[last].reason, Some(DISTANCE));
    assert!(report.members[0].top > 1.3, "standing: {}", report.members[0].top);
    assert!(
        report.members[FALLS].top < 0.9,
        "fell: {}",
        report.members[FALLS].top
    );
}

#[test]
fn a_small_budget_takes_the_farthest_clothes_first() {
    let whole = run_crew(&CrewConfig {
        steps: 20,
        ..CrewConfig::default()
    })
    .expect("whole budget");
    let tight = run_crew(&CrewConfig {
        steps: 20,
        // Two garments of 312 particles fit, three do not.
        particle_budget: Some(700),
        ..CrewConfig::default()
    })
    .expect("tight budget");
    let levels = |report: &physics_lab::crew::CrewReport| -> Vec<GarmentLevel> {
        report.members.iter().map(|member| member.level).collect()
    };
    assert_eq!(levels(&whole)[..4], [GarmentLevel::XpbdLod; 4]);
    assert_eq!(levels(&tight)[..2], [GarmentLevel::XpbdLod; 2]);
    assert_eq!(levels(&tight)[2..4], [GarmentLevel::Skinned; 2]);
    assert_eq!(tight.members[2].reason, Some(PARTICLE_BUDGET));
    assert!(
        tight.changes.iter().any(|(member, _, to, reason)| {
            *member == 2 && *to == GarmentLevel::Skinned && *reason == PARTICLE_BUDGET
        }),
        "{:?}",
        tight.changes
    );
}
