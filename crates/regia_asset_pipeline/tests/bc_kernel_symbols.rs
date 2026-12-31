// SPDX-License-Identifier: MPL-2.0
//! The BC encoder kernels Regia links on FreeBSD are the x86_64 Linux archive of `intel_tex_2`
//! (`vendor/intel_tex_2/REGIA-PATCHES.md`). That holds only while every object in the archive is an
//! x86-64 ELF object that imports nothing but plain C library functions. This test reads the archive's
//! symbol tables, so a replaced archive is checked on every host, not only by a FreeBSD link.

use std::collections::BTreeSet;
use std::path::Path;

const ARCHIVE: &str = "../../vendor/intel_tex_2/src/ispc/libkernelx86_64-unknown-linux-gnu.a";
const ALLOWED_IMPORTS: [&str; 3] = ["abort", "memcpy", "puts"];

/// Symbols an object defines for others, and symbols it needs from others.
#[derive(Default)]
struct Symbols {
    defined: BTreeSet<String>,
    undefined: BTreeSet<String>,
}

/// The little-endian unsigned integer of `len` bytes at `at`.
fn uint(bytes: &[u8], at: usize, len: usize) -> Result<usize, String> {
    let field = bytes
        .get(at..at + len)
        .ok_or_else(|| format!("{len} bytes at {at} are past the end"))?;
    Ok(field
        .iter()
        .rev()
        .fold(0, |value, &byte| (value << 8) | usize::from(byte)))
}

/// The object members of a Unix `ar` archive. The symbol index and the long-name table are skipped.
fn members(archive: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut rest = archive.strip_prefix(b"!<arch>\n").ok_or("not an ar archive")?;
    let mut objects = Vec::new();
    while !rest.is_empty() {
        let (header, body) = rest.split_at_checked(60).ok_or("a cut-off member header")?;
        if !header.ends_with(b"`\n") {
            return Err("a broken member header".into());
        }
        let name = String::from_utf8_lossy(&header[..16]);
        let size: usize = String::from_utf8_lossy(&header[48..58])
            .trim()
            .parse()
            .map_err(|e| format!("member size of {name}: {e}"))?;
        let object = body.get(..size).ok_or("a cut-off member")?;
        if !matches!(name.trim(), "/" | "//" | "/SYM64/") {
            objects.push(object);
        }
        // Members start at even offsets.
        rest = body.get(size + size % 2..).unwrap_or_default();
    }
    Ok(objects)
}

/// Add the global symbols of one ELF64 object to `symbols`.
fn read_object(object: &[u8], symbols: &mut Symbols) -> Result<(), String> {
    // Class 64-bit, little-endian; type relocatable; machine x86-64.
    if !object.starts_with(b"\x7fELF\x02\x01") || uint(object, 16, 2)? != 1 || uint(object, 18, 2)? != 62 {
        return Err("a member is not a relocatable x86-64 ELF object".into());
    }
    let (table, entry, count) = (uint(object, 40, 8)?, uint(object, 58, 2)?, uint(object, 60, 2)?);
    let section = |index: usize| table + index * entry;
    let mut symbol_tables = 0;
    for header in (0..count).map(section) {
        const SHT_SYMTAB: usize = 2;
        if uint(object, header + 4, 4)? != SHT_SYMTAB {
            continue;
        }
        symbol_tables += 1;
        let (start, size) = (uint(object, header + 24, 8)?, uint(object, header + 32, 8)?);
        let names = uint(object, section(uint(object, header + 40, 4)?) + 24, 8)?;
        // 24-byte rows; the first is the reserved null symbol.
        for row in (start..start + size).step_by(24).skip(1) {
            let local = uint(object, row + 4, 1)? >> 4 == 0;
            if local {
                continue;
            }
            let name = object
                .get(names + uint(object, row, 4)?..)
                .and_then(|text| text.split(|&byte| byte == 0).next())
                .ok_or("a symbol name past the end")?;
            let name = String::from_utf8_lossy(name).into_owned();
            let undefined = uint(object, row + 6, 2)? == 0;
            if undefined {
                symbols.undefined.insert(name);
            } else {
                symbols.defined.insert(name);
            }
        }
    }
    if symbol_tables != 1 {
        return Err(format!("{symbol_tables} symbol tables in one object"));
    }
    Ok(())
}

fn read_archive(archive: &[u8]) -> Result<Symbols, String> {
    let objects = members(archive)?;
    if objects.is_empty() {
        return Err("no objects in the archive".into());
    }
    let mut symbols = Symbols::default();
    for object in objects {
        read_object(object, &mut symbols)?;
    }
    Ok(symbols)
}

fn imports(symbols: &Symbols) -> Vec<&str> {
    symbols
        .undefined
        .difference(&symbols.defined)
        .map(String::as_str)
        .collect()
}

#[test]
fn the_linux_kernels_import_only_c_library_functions() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(ARCHIVE);
    let archive = std::fs::read(&path).expect("the vendored kernel archive");
    let symbols = read_archive(&archive).expect("an archive of ELF objects");
    assert_eq!(
        imports(&symbols),
        ALLOWED_IMPORTS,
        "the FreeBSD build links this archive (vendor/intel_tex_2/REGIA-PATCHES.md)"
    );
    for kernel in ["BC1", "BC3", "BC4", "BC5", "BC6H", "BC7"] {
        let function = format!("CompressBlocks{kernel}_ispc");
        assert!(symbols.defined.contains(&function), "{function} is missing");
    }
}

/// The reader reports what it must: the ASTC kernels need more than the C library functions above.
#[test]
fn the_reader_sees_the_imports_of_the_astc_kernels() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor/intel_tex_2/src/ispc/libkernel_astcx86_64-unknown-linux-gnu.a");
    let archive = std::fs::read(&path).expect("the vendored kernel archive");
    let symbols = read_archive(&archive).expect("an archive of ELF objects");
    assert!(
        imports(&symbols).contains(&"pack_block_c"),
        "{:?}",
        imports(&symbols)
    );
    let cut = &archive[..archive.len() / 2];
    assert!(read_archive(cut).is_err(), "a cut-off archive is refused");
    assert!(read_archive(b"!<arch>\n").is_err(), "an empty archive is refused");
}
