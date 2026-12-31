// SPDX-License-Identifier: MPL-2.0
//! Socket tile set (`.wfctiles.ron`, `wfc-tileset` v1): parse, compile adjacency, write canonical RON.

use regia_procgen::wfc_tileset::{
    WFC_TILESET_FORMAT, WFC_TILESET_FORMAT_VERSION, WfcSockets, WfcTileRecord, WfcTileSetFile,
};

use super::{FuzzInput, FuzzTarget};

fn fixture() -> String {
    let file = WfcTileSetFile::new(
        2,
        vec![
            WfcTileRecord {
                name: "grass".to_string(),
                weight: 6.0,
                sockets: WfcSockets::horizontal("0", "0", "0", "0"),
            },
            WfcTileRecord {
                name: "road_ew".to_string(),
                weight: 1.0,
                sockets: WfcSockets::horizontal("1", "0", "1", "0"),
            },
        ],
    );
    file.to_ron().unwrap_or_default()
}

fn load(text: &str) -> Result<String, String> {
    let file = WfcTileSetFile::from_ron(text)?;
    let _compiled = file.compile().map_err(|err| err.to_string())?;
    file.to_ron()
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "wfc_tileset_parse",
        format: Some(WFC_TILESET_FORMAT),
        format_version: WFC_TILESET_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Text { fixture, load },
    }]
}
