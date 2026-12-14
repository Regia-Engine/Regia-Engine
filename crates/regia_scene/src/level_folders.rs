// SPDX-License-Identifier: MPL-2.0
//! The editor Outliner's folder list of a level (scene format v16, ADR-12507): a level resource
//! that names the folders the level keeps even when no entity is in them.
//!
//! A folder that holds entities is already saved through its members' [`EditorFolder`]
//! components; [`LevelFolders`] carries the ones that would otherwise be lost on save (a New
//! Folder nothing was moved into yet). No runtime system reads it, so it changes nothing at play
//! time.
//!
//! [`EditorFolder`]: crate::components::EditorFolder

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::format::{SceneFile, SceneFormatError};

/// Type path of [`LevelFolders`] in a scene file's `resources`.
pub const LEVEL_FOLDERS_PATH: &str = "regia_scene::level_folders::LevelFolders";

/// The Outliner folders a level keeps without members: `/`-separated paths such as
/// `"Lights/Street"`, outermost folder first, sorted, each listed once.
#[derive(Resource, Reflect, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[reflect(Resource, Default)]
#[serde(default)]
pub struct LevelFolders {
    /// The folder paths, sorted and without duplicates.
    pub paths: Vec<String>,
}

impl LevelFolders {
    /// A folder list from any paths: blank ones are dropped, the rest sorted and deduplicated.
    #[must_use]
    pub fn new<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut paths: Vec<String> = paths
            .into_iter()
            .map(Into::into)
            .filter(|path| !path.trim().is_empty())
            .collect();
        paths.sort();
        paths.dedup();
        Self { paths }
    }

    /// Reads the folder list from a scene file's resources (`None` when the level keeps none).
    pub fn from_scene(scene: &SceneFile) -> Option<Result<Self, SceneFormatError>> {
        scene
            .resources
            .get(LEVEL_FOLDERS_PATH)
            .map(|raw| ron::from_str::<Self>(raw.get_ron()).map_err(SceneFormatError::from))
    }

    /// Writes the folder list into a scene file's resources, or removes the entry when the list
    /// is empty, so a level without empty folders saves as before.
    ///
    /// # Errors
    /// When the list does not serialize.
    pub fn write_to(&self, scene: &mut SceneFile) -> Result<(), SceneFormatError> {
        if self.paths.is_empty() {
            scene.resources.remove(LEVEL_FOLDERS_PATH);
            return Ok(());
        }
        let text = ron::to_string(self)?;
        let raw = ron::value::RawValue::from_ron(&text)?;
        scene
            .resources
            .insert(LEVEL_FOLDERS_PATH.to_owned(), raw.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_sorted_deduplicated_and_blank_free() {
        let folders = LevelFolders::new(["Props", "Lights/Street", " ", "Props", ""]);
        assert_eq!(folders.paths, ["Lights/Street", "Props"]);
    }

    #[test]
    fn the_folder_list_round_trips_through_a_scene_file() {
        let mut scene = SceneFile::default();
        assert!(LevelFolders::from_scene(&scene).is_none());
        LevelFolders::new(["Lights/Street", "Empty"])
            .write_to(&mut scene)
            .expect("write");
        let back = LevelFolders::from_scene(&scene)
            .expect("present")
            .expect("parses");
        assert_eq!(back.paths, ["Empty", "Lights/Street"]);
        LevelFolders::default().write_to(&mut scene).expect("write empty");
        assert!(!scene.resources.contains_key(LEVEL_FOLDERS_PATH));
    }
}
