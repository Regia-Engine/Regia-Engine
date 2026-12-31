// SPDX-License-Identifier: MPL-2.0
use std::sync::Arc;

use regia_physics::cloth::garment::GarmentError;

use super::*;

#[test]
fn a_missing_garment_is_asked_for_once_until_it_is_reloaded() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let mut library = GarmentLibrary::default();
    assert_eq!(
        library
            .get("coat.garment.ron", None)
            .expect_err("no loader")
            .code(),
        "garment_asset_invalid"
    );
    library.set_loader(Arc::new(move |path| {
        counter.fetch_add(1, Ordering::Relaxed);
        Err(GarmentError::AssetInvalid {
            reason: format!("{path} does not exist"),
        })
    }));
    for _ in 0..3 {
        assert!(library.get("coat.garment.ron", None).is_err());
    }
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    let before = library.generation();
    library.reload("coat.garment.ron");
    assert!(library.generation() > before);
    assert!(library.get("coat.garment.ron", None).is_err());
    assert_eq!(asked.load(Ordering::Relaxed), 2);
}

#[test]
fn a_solver_setting_replaces_the_choice_of_the_file_only_when_it_names_one() {
    assert_eq!(GarmentSolverSetting::Asset.choice(), None);
    assert_eq!(
        GarmentSolverSetting::Skinned.choice(),
        Some(GarmentSolverChoice::Skinned)
    );
}
