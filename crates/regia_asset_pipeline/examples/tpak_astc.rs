// SPDX-License-Identifier: MPL-2.0
//! Transcodes a desktop-cooked terrain pack (a partner game's `cooked/terrain.tpak`, bytes `44 4f 32 37 54 50 4b 31`: magic,
//! little-endian u32 index length, JSON index, KTX2 blobs in index order) to the Android
//! cook's ASTC with [`regia_asset_pipeline::transcode_bcn_ktx2_to_astc`], keeping the index.
//!
//! `cargo run --release -p regia_asset_pipeline --example tpak_astc -- <in.tpak> <out.tpak> [low]`
//!
//! A measurement tool for running a desktop pack on a phone; a shell that
//! has the terrain sources should cook them with `cook_terrain_material(.., "android", ..)`.

use std::process::ExitCode;
use std::time::Instant;

use regia_asset_pipeline::astc::AstcContent;
use regia_asset_pipeline::{TextureCookQuality, transcode_bcn_ktx2_to_astc};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        eprintln!("usage: tpak_astc <in.tpak> <out.tpak> [low]");
        return ExitCode::FAILURE;
    };
    let quality = if args.get(2).is_some_and(|q| q == "low") {
        TextureCookQuality::Low
    } else {
        TextureCookQuality::High
    };
    match run(input, output, quality) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(input: &str, output: &str, quality: TextureCookQuality) -> Result<(), String> {
    let bytes = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    if bytes.len() < 12 || bytes[..8] != [0x44, 0x4f, 0x32, 0x37, 0x54, 0x50, 0x4b, 0x31] {
        return Err("not a terrain texture pack".into());
    }
    let n = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let index_end = 12usize.checked_add(n).ok_or("index length overflow")?;
    let mut index: serde_json::Value =
        serde_json::from_slice(bytes.get(12..index_end).ok_or("short index")?).map_err(|e| e.to_string())?;
    let blobs = index["blobs"].as_array_mut().ok_or("no blobs")?;
    let mut at = index_end;
    let mut out_blobs = Vec::with_capacity(blobs.len());
    let start = Instant::now();
    for blob in blobs.iter_mut() {
        let len = usize::try_from(blob["len"].as_u64().ok_or("blob without len")?)
            .map_err(|_| "blob length overflow")?;
        let end = at.checked_add(len).ok_or("blob length overflow")?;
        let data = bytes.get(at..end).ok_or("truncated blob")?;
        at = end;
        let section = blob["section"].as_str().unwrap_or_default().to_string();
        let t = Instant::now();
        // Terrain normal arrays (layer and macro) are read as `.rg` by the terrain shader.
        let astc = transcode_bcn_ktx2_to_astc(data, quality, AstcContent::Rg)
            .map_err(|e| format!("{section}: {e}"))?;
        eprintln!(
            "{section:>20} {:>9} -> {:>9} bytes ({:.1} s)",
            len,
            astc.len(),
            t.elapsed().as_secs_f32()
        );
        blob["len"] = serde_json::Value::from(astc.len() as u64);
        out_blobs.push(astc);
    }
    let index = serde_json::to_vec(&index).map_err(|e| e.to_string())?;
    let mut out = [0x44, 0x4f, 0x32, 0x37, 0x54, 0x50, 0x4b, 0x31].to_vec();
    let index_len = u32::try_from(index.len()).map_err(|_| "index length overflow")?;
    out.extend_from_slice(&index_len.to_le_bytes());
    out.extend_from_slice(&index);
    for blob in &out_blobs {
        out.extend_from_slice(blob);
    }
    std::fs::write(output, &out).map_err(|e| format!("{output}: {e}"))?;
    eprintln!(
        "{} blobs, {} -> {} bytes in {:.1} s",
        out_blobs.len(),
        bytes.len(),
        out.len(),
        start.elapsed().as_secs_f32()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_pack_is_read_and_written_without_signature_changes() {
        let dir = regia_test_utils::unique_temp_dir("texture-pack-legacy");
        let input = dir.join("in.tpak");
        let output = dir.join("out.tpak");
        let mut bytes = vec![68, 79, 50, 55, 84, 80, 75, 49];
        let index = br#"{"blobs":[]}"#;
        bytes.extend_from_slice(&(index.len() as u32).to_le_bytes());
        bytes.extend_from_slice(index);
        std::fs::write(&input, &bytes).expect("input");
        run(
            input.to_str().expect("path"),
            output.to_str().expect("path"),
            TextureCookQuality::Low,
        )
        .expect("legacy pack");
        assert_eq!(std::fs::read(output).expect("output"), bytes);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
    #[test]
    fn oversized_texture_pack_blob_is_rejected_without_panicking() {
        let dir = regia_test_utils::TempDir::new("oversized-texture-pack");
        let input = dir.join("input.tpak");
        let output = dir.join("output.tpak");
        let index =
            serde_json::to_vec(&serde_json::json!({"blobs":[{"len":u64::MAX,"section":"layer_albedo"}]}))
                .expect("index");
        let mut bytes = vec![68, 79, 50, 55, 84, 80, 75, 49];
        bytes.extend_from_slice(&(index.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&index);
        std::fs::write(&input, bytes).expect("fixture");
        let result = run(
            input.to_str().expect("path"),
            output.to_str().expect("path"),
            TextureCookQuality::Low,
        );
        assert!(result.is_err(), "oversized blob must be a recoverable error");
        assert!(!output.exists());
    }
}
