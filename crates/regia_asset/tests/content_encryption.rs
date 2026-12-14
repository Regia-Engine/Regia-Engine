// SPDX-License-Identifier: MPL-2.0
//! Sealed-pak loading through the compile-time content key, without an installed runtime key.
//! Run with `REGIA_TEST_REQUIRE_EMBEDDED_KEY=1` and `REGIA_CONTENT_KEY_EMBED` to require the
//! embedded-key path; the ordinary test run checks the missing-key path.

use regia_asset::pak::{FPAK_VERSION, PakEntry, PakToc, encode_pak_header, pak_entry_hash};
use regia_asset::pak_seal::{ContentKey, SealError, built_in_content_key, seal};
use regia_asset::{AssetId, PakError, PakReader};
use regia_core::id::TypePathHash;

#[test]
fn runtime_opens_a_sealed_pak_with_the_compiled_key() -> Result<(), Box<dyn std::error::Error>> {
    let embedded = built_in_content_key();
    if std::env::var_os("REGIA_TEST_REQUIRE_EMBEDDED_KEY").is_some() {
        assert!(
            embedded.is_some(),
            "this run requires a key compiled into regia_asset"
        );
    }
    let key = embedded
        .clone()
        .unwrap_or_else(|| ContentKey::from_bytes([0x31; 32]));
    let id = AssetId::new_random();
    let payload = b"a packaged asset opened through the runtime's content key";
    let offset = 4096;
    let mut plain = vec![0; offset];
    plain.extend_from_slice(payload);
    let toc_offset = plain.len() as u64;
    let toc = postcard::to_allocvec(&PakToc {
        entries: vec![PakEntry {
            id,
            type_tag: TypePathHash(0),
            offset: offset as u64,
            size: payload.len() as u64,
            compressed_size: payload.len() as u64,
            block_table_offset: 0,
            hash: pak_entry_hash(payload),
        }],
        manifest: Vec::new(),
        dependencies: Vec::new(),
    })?;
    let hash = *blake3::hash(&plain).as_bytes();
    plain.extend_from_slice(&toc);
    plain[..60].copy_from_slice(&encode_pak_header(
        FPAK_VERSION,
        0,
        toc_offset,
        toc.len() as u64,
        &hash,
    ));
    let sealed = seal(&plain, &key)?;
    let dir = regia_test_utils::unique_temp_dir("compiled_content_key");
    let path = dir.join("base.fpak");
    std::fs::write(&path, &sealed)?;
    let from_file = PakReader::open(&path);
    let from_bytes = PakReader::from_bytes(sealed.clone(), "base.fpak", sealed.len() as u64);
    if embedded.is_some() {
        assert_eq!(from_file?.read_decompressed(id)?, payload);
        assert_eq!(from_bytes?.read_decompressed(id)?, payload);
    } else {
        assert!(matches!(from_file, Err(PakError::Sealed(SealError::NoKey))));
        assert!(matches!(from_bytes, Err(PakError::Sealed(SealError::NoKey))));
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
