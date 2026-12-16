// SPDX-License-Identifier: MPL-2.0
//! The pipeline manifest (`.rpman` v1, ADR-14654, `docs/formats/pipeline-manifest.md`): a framed RON
//! body under a magic, version, length and BLAKE3 header. The loader answers every bad file with a
//! reject reason and an empty manifest; the target turns that reason into the error.

use regia_render::pipeline_manifest::{
    MANIFEST_FORMAT, MANIFEST_VERSION, ManifestEntry, ManifestKey, PipelineManifest, kinds, load,
};

use super::{FuzzInput, FuzzTarget};

fn fixture() -> Vec<u8> {
    PipelineManifest {
        key: ManifestKey {
            backend: "Vulkan".into(),
            vendor: 0x10de,
            device: 0x2704,
            driver: "NVIDIA".into(),
            driver_info: "580.1".into(),
            wgpu: "30".into(),
            engine: "0.9.0".into(),
            shaders: "0123456789abcdef".into(),
        },
        entries: vec![
            ManifestEntry {
                kind: kinds::FORWARD_SET.into(),
                key: "format=Rgba16Float;encode=false;double_sided=false;samples=1".into(),
                site: "crates/regia_render/src/frame/pipelines.rs:10:5".into(),
                desc: "stage=render;label=Some(\"forward\")".into(),
                tags: vec!["boot".into()],
                created: 1,
                first_frame: 0,
                last_frame: 3,
            },
            ManifestEntry {
                kind: kinds::COMPUTE.into(),
                key: String::new(),
                site: "crates/regia_render/src/post.rs:20:9".into(),
                desc: "stage=compute;label=Some(\"exposure\");entry=Some(\"main\")".into(),
                tags: Vec::new(),
                created: 2,
                first_frame: 1,
                last_frame: 1,
            },
        ],
    }
    .encode()
}

fn load_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let loaded = load(bytes, None);
    match loaded.rejected {
        Some(reason) => Err(format!("{}: {reason}", reason.code())),
        None => Ok(loaded.manifest.encode()),
    }
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "pipeline-manifest",
        format: Some(MANIFEST_FORMAT),
        format_version: MANIFEST_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes {
            fixture,
            load: load_bytes,
        },
    }]
}
