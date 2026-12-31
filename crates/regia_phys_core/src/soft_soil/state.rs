// SPDX-License-Identifier: MPL-2.0
//! Save, load and digest of the soft-soil grid.

use std::collections::BTreeMap;

use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::contact::Scratch;
use super::grid::{
    MIN_NORMAL_Y, SoilCell, SoilGrid, SoilGridConfig, TILE_CELLS, Tile, key_in_range, tile_in_range,
};
use super::params::SoilParams;

fn save_cell(w: &mut DetWriter, cell: &SoilCell) {
    let SoilCell {
        base,
        fill,
        pending,
        plastic,
        elastic,
        yield_pressure,
        shear,
        normal,
    } = *cell;
    for value in [base, fill, pending, plastic, elastic, yield_pressure] {
        w.f32(value);
    }
    for value in shear.to_array().into_iter().chain(normal.to_array()) {
        w.f32(value);
    }
}

fn load_cell(r: &mut DetReader<'_>) -> Result<SoilCell, DetStateError> {
    let mut values = [0.0_f32; 12];
    for value in &mut values {
        *value = r.f32()?;
    }
    let [
        base,
        fill,
        pending,
        plastic,
        elastic,
        yield_pressure,
        sx,
        sy,
        sz,
        nx,
        ny,
        nz,
    ] = values;
    let finite = values.iter().all(|value| value.is_finite());
    let signs = pending >= 0.0 && plastic >= 0.0 && elastic >= 0.0 && yield_pressure >= 0.0;
    if !(finite && signs && ny >= MIN_NORMAL_Y) {
        return Err(DetStateError::bad_value("invalid soil cell"));
    }
    Ok(SoilCell {
        base,
        fill,
        pending,
        plastic,
        elastic,
        yield_pressure,
        shear: Vec3::new(sx, sy, sz),
        normal: Vec3::new(nx, ny, nz),
    })
}

/// A sorted list of cell keys with no repeats, every key inside the grid's index range.
fn load_keys(r: &mut DetReader<'_>, what: &str) -> Result<Vec<u64>, DetStateError> {
    let keys = r.seq(DetReader::u64)?;
    let ordered = keys.windows(2).all(|pair| pair[0] < pair[1]);
    if !ordered || !keys.iter().all(|&key| key_in_range(key)) {
        return Err(DetStateError::bad_value(format_args!("invalid soil {what} list")));
    }
    Ok(keys)
}

impl DetState for SoilGrid {
    const STATE_TAG: [u8; 8] = *b"softsoil";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let Self {
            config,
            tick,
            index,
            tiles,
            active,
            prev_contacts,
            scratch: _,
        } = self;
        let SoilGridConfig {
            params,
            cell_size,
            max_tiles,
            displacement,
            relax_rounds,
            max_active,
        } = *config;
        let SoilParams {
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle,
        } = params;
        for value in [
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle,
            cell_size,
        ] {
            w.f32(value);
        }
        w.u32(max_tiles);
        w.bool(displacement);
        w.u32(relax_rounds);
        w.u32(max_active);
        w.u64(*tick);
        // Tiles go out in key order, whatever slots they sit in.
        w.length(index.len());
        for &slot in index.values() {
            let tile = &tiles[slot as usize];
            w.u64(tile.key);
            w.u64(tile.last_touch);
            for cell in &tile.cells {
                save_cell(w, cell);
            }
        }
        w.seq(active, |w, &key| w.u64(key));
        w.seq(prev_contacts, |w, &key| w.u64(key));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mut soil = [0.0_f32; 10];
        for value in &mut soil {
            *value = r.f32()?;
        }
        let [
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle,
            cell_size,
        ] = soil;
        let config = SoilGridConfig {
            params: SoilParams {
                cohesive_modulus,
                frictional_modulus,
                sinkage_exponent,
                cohesion,
                friction_angle,
                shear_modulus,
                elastic_stiffness,
                damping,
                bulldozing_angle,
            },
            cell_size,
            max_tiles: r.u32()?,
            displacement: r.bool()?,
            relax_rounds: r.u32()?,
            max_active: r.u32()?,
        };
        if !config.validate() {
            return Err(DetStateError::bad_value("invalid soil grid configuration"));
        }
        let tick = r.u64()?;
        let count = r.length()?;
        if count > config.max_tiles as usize {
            return Err(DetStateError::bad_value("more soil tiles than the tile budget"));
        }
        // Tiles are stored as they are read: a declared count reserves nothing by itself.
        let mut tiles: Vec<Tile> = Vec::new();
        let mut index = BTreeMap::new();
        let mut last_key = None;
        for slot in 0..count {
            let key = r.u64()?;
            let last_touch = r.u64()?;
            let ordered = last_key.is_none_or(|last| last < key);
            if !(ordered && tile_in_range(key) && last_touch <= tick) {
                return Err(DetStateError::bad_value("invalid soil tile"));
            }
            last_key = Some(key);
            let mut cells = [SoilCell::fresh(0.0, Vec3::Y); TILE_CELLS];
            for cell in &mut cells {
                *cell = load_cell(r)?;
            }
            tiles.push(Tile {
                key,
                last_touch,
                cells,
            });
            index.insert(key, slot as u32);
        }
        let active = load_keys(r, "sliding cell")?;
        if active.len() > config.max_active as usize {
            return Err(DetStateError::bad_value("more sliding soil cells than the limit"));
        }
        let prev_contacts = load_keys(r, "contact cell")?;
        // A contact cell always lies in a tile of the step that pressed it.
        if count == 0 && !prev_contacts.is_empty() {
            return Err(DetStateError::bad_value("soil contact cells without tiles"));
        }
        Ok(Self {
            config,
            tick,
            index,
            tiles,
            active,
            prev_contacts,
            scratch: Scratch::default(),
        })
    }
}

impl StateHash for SoilGrid {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            config,
            tick,
            index,
            tiles,
            active,
            prev_contacts,
            scratch: _,
        } = self;
        let SoilGridConfig {
            params,
            cell_size,
            max_tiles,
            displacement,
            relax_rounds,
            max_active,
        } = *config;
        let SoilParams {
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle,
        } = params;
        for value in [
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle,
            cell_size,
        ] {
            mix.f32(value);
        }
        mix.u64(u64::from(max_tiles));
        mix.u64(u64::from(displacement));
        mix.u64(u64::from(relax_rounds));
        mix.u64(u64::from(max_active));
        mix.u64(*tick);
        mix.u64(index.len() as u64);
        for &slot in index.values() {
            let tile = &tiles[slot as usize];
            mix.u64(tile.key);
            mix.u64(tile.last_touch);
            for cell in &tile.cells {
                let SoilCell {
                    base,
                    fill,
                    pending,
                    plastic,
                    elastic,
                    yield_pressure,
                    shear,
                    normal,
                } = *cell;
                for value in [base, fill, pending, plastic, elastic, yield_pressure] {
                    mix.f32(value);
                }
                for value in shear.to_array().into_iter().chain(normal.to_array()) {
                    mix.f32(value);
                }
            }
        }
        for list in [active, prev_contacts] {
            mix.u64(list.len() as u64);
            for &key in list {
                mix.u64(key);
            }
        }
    }
}

impl SoilGrid {
    /// A digest of the whole soil state: the configuration, the step count, every tile in key order,
    /// and the lists of sliding and contact cells. Two grids with one digest behave the same from
    /// here on, on every platform and for every worker count.
    pub fn digest(&self) -> u64 {
        self.state_hash()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PinnedLibm;
    use crate::soft_soil::grid::{MAX_INDEX, tile_of};
    use crate::soft_soil::{FlatSurface, Footprint};
    use crate::state::{self, DetReadLimits};

    fn driven() -> SoilGrid {
        let mut grid = SoilGrid::new(SoilGridConfig::new(SoilParams::WET_SAND)).expect("valid");
        let mut out = Vec::new();
        for n in 0..40 {
            let x = 0.02 * n as f32;
            let wheel = Footprint::wheel(1, Vec3::new(x, 0.37, 0.0), Vec3::Z, 0.4, 0.15)
                .with_velocity(Vec3::new(1.2, 0.0, 0.0), Vec3::new(0.0, 0.0, -3.5));
            grid.step(&PinnedLibm, &FlatSurface(0.0), 1.0 / 60.0, &[wheel], &mut out)
                .expect("valid step");
        }
        grid
    }

    #[test]
    fn a_saved_grid_loads_to_the_same_state() {
        let grid = driven();
        assert!(grid.tile_count() > 1 && !grid.prev_contacts.is_empty() && !grid.active.is_empty());
        assert!(
            grid.prev_contacts
                .iter()
                .all(|&key| grid.index.contains_key(&tile_of(key)))
        );
        let bytes = state::to_bytes(&grid).expect("saves");
        let loaded: SoilGrid = state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("loads");
        assert_eq!(loaded.digest(), grid.digest());
        assert_eq!(state::to_bytes(&loaded).expect("saves"), bytes);
        assert_eq!(loaded.volume(), grid.volume());
        assert_ne!(
            SoilGrid::new(*grid.config()).expect("valid").digest(),
            grid.digest()
        );
    }

    #[test]
    fn a_grid_pressed_at_the_edge_of_its_range_loads() {
        let config = SoilGridConfig {
            cell_size: 1.0,
            ..SoilGridConfig::new(SoilParams::DRY_SAND)
        };
        let edge = MAX_INDEX as f32;
        let mut taken = 0;
        for back in [0.0_f32, 16.0, 32.0, 64.0, 96.0, 128.0] {
            let mut grid = SoilGrid::new(config).expect("valid");
            let mut out = Vec::new();
            let wheel = Footprint::wheel(1, Vec3::new(edge - back, 1.5, 0.0), Vec3::Z, 2.0, 1.5);
            for _ in 0..4 {
                grid.step(&PinnedLibm, &FlatSurface(0.0), 1.0 / 60.0, &[wheel], &mut out)
                    .expect("valid step");
            }
            taken += u32::from(out[0].cells > 0);
            let bytes = state::to_bytes(&grid).expect("saves");
            let loaded: SoilGrid = state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("loads");
            assert_eq!(loaded.digest(), grid.digest(), "{back} cells from the edge");
        }
        assert!(taken > 0, "no wheel near the edge pressed on the soil");
    }

    #[test]
    fn damaged_states_are_refused() {
        let grid = driven();
        let bytes = state::to_bytes(&grid).expect("saves");
        // Byte offsets of the fixed head: 10 floats, the tile budget, the switch, two counts, the
        // step count, the tile count, then the first tile's key and step.
        let tick_at = 10 * 4 + 4 + 1 + 4 + 4;
        let first_tile = tick_at + 8 + 4;
        let damage = |at: usize, with: &[u8]| {
            let mut bad = bytes.clone();
            bad[at..at + with.len()].copy_from_slice(with);
            state::from_bytes::<SoilGrid>(&bad, DetReadLimits::DEFAULT)
                .err()
                .map(|e| e.code())
        };
        assert_eq!(
            damage(0, &f32::NAN.to_le_bytes()),
            Some("bad_value"),
            "soil value"
        );
        assert_eq!(damage(36, &0.0_f32.to_le_bytes()), Some("bad_value"), "cell size");
        assert_eq!(damage(40, &0_u32.to_le_bytes()), Some("bad_value"), "tile budget");
        assert_eq!(
            damage(tick_at, &0_u64.to_le_bytes()),
            Some("bad_value"),
            "tile newer than the grid"
        );
        assert_eq!(
            damage(first_tile, &u64::MAX.to_le_bytes()),
            Some("bad_value"),
            "tile key"
        );
        let normal_y = first_tile + 16 + 10 * 4;
        assert_eq!(
            damage(normal_y, &0.0_f32.to_le_bytes()),
            Some("bad_value"),
            "cell normal"
        );
        let plastic = first_tile + 16 + 3 * 4;
        assert_eq!(
            damage(plastic, &(-1.0_f32).to_le_bytes()),
            Some("bad_value"),
            "plastic sinkage"
        );
        assert!(state::from_bytes::<SoilGrid>(&bytes[..bytes.len() - 3], DetReadLimits::DEFAULT).is_err());
    }
}
