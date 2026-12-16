// SPDX-License-Identifier: MPL-2.0
//! The counting switch with a [`TaggingAllocator`] installed with counting off (ADR-14509):
//! nothing is counted and the snapshot reports counting disabled until `enable_counting`, and
//! `disable_counting` turns it off again.
//!
//! The switch is process-wide, so the whole sequence is one test.

use regia_core::memory::{self, MemoryOwner, Subsystem, TaggingAllocator};

#[global_allocator]
static ALLOC: TaggingAllocator = TaggingAllocator::system().counting_off();

const MIB: usize = 1 << 20;

static OWNER: MemoryOwner = MemoryOwner::new(Subsystem::Gameplay, "gameplay.counting_switch");

/// Allocates a 1 MiB block in the Gameplay scope and keeps it until the caller drops it.
fn gameplay_block() -> Vec<u8> {
    memory::scoped(Subsystem::Gameplay, || vec![1u8; MIB])
}

#[test]
fn counting_stays_off_until_enabled_and_turns_off_again() {
    // Off from the start: the allocator is there, but nothing is counted.
    let early = gameplay_block();
    assert!(memory::tagging_allocator_present());
    assert!(!memory::counting_enabled());
    assert!(!memory::tracking_installed());
    assert_eq!(memory::live_heap_bytes(), None);
    let off = memory::snapshot();
    assert!(!off.tracking, "the snapshot reports counting disabled");
    assert_eq!(off, memory::MemorySnapshot::default());

    // On: new blocks are counted against their subsystem.
    memory::enable_counting();
    let counted = gameplay_block();
    assert!(memory::counting_enabled());
    let on = memory::snapshot();
    assert!(on.tracking);
    let gameplay = on.subsystem(Subsystem::Gameplay);
    assert!(
        gameplay.live_bytes >= MIB as u64,
        "the block made after enable_counting is live: {}",
        gameplay.live_bytes
    );
    assert!(
        gameplay.live_bytes < 2 * MIB as u64,
        "the block made before enable_counting is not: {}",
        gameplay.live_bytes
    );
    // Freeing the uncounted block takes nothing off the ledger.
    drop(early);
    assert_eq!(
        memory::snapshot().subsystem(Subsystem::Gameplay).live_bytes,
        gameplay.live_bytes
    );

    // A named owner's block is counted against its row too.
    let owned = memory::scoped_owner(&OWNER, || vec![2u8; MIB]);
    assert!(memory::owner_snapshot().live_bytes(OWNER.name()) >= MIB as u64);

    // Off again: the snapshot is the untracked one, the owner rows are empty like it, and the
    // counted blocks still leave the ledger when freed, so turning counting back on finds it
    // balanced.
    memory::disable_counting();
    assert!(!memory::counting_enabled());
    assert!(!memory::snapshot().tracking);
    assert_eq!(memory::live_heap_bytes(), None);
    assert!(
        memory::owner_snapshot().is_empty(),
        "owner rows are not reported while counting is off"
    );
    drop(counted);
    drop(owned);
    memory::enable_counting();
    let after = memory::snapshot().subsystem(Subsystem::Gameplay);
    assert!(
        after.live_bytes < MIB as u64,
        "the counted blocks left the ledger while counting was off: {}",
        after.live_bytes
    );
    assert!(
        memory::owner_snapshot().live_bytes(OWNER.name()) < MIB as u64,
        "the owner's block left its row while counting was off"
    );
}
