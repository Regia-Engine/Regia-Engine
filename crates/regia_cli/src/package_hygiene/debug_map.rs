// SPDX-License-Identifier: MPL-2.0
//! Mach-O debug-map gate, original Rust (ADR-12065).
//!
//! Apple's linker leaves a debug map in an executable's symbol table: `N_OSO` stab entries that name,
//! by absolute path, every object file and archive member whose DWARF a debugger should read later.
//! The linker writes those paths, not rustc, so `--remap-path-prefix` never reaches them: an
//! unstripped Mach-O names the builder's home directory whatever the account is called (the private
//! names of the string gate only cover this network's accounts). A shipped Mach-O must carry no
//! debug map: `strip -S` removes it, and the dSYM made before the strip is the symbolication artifact.
//!
//! Layouts from Apple's public headers (`mach-o/loader.h`, `mach-o/nlist.h`, `mach-o/stab.h`,
//! `mach-o/fat.h`); the parser reads bounds-checked fields only and never trusts a count or offset.

/// `LC_SYMTAB`: the load command naming the symbol and string tables.
const LC_SYMTAB: u32 = 0x2;
/// `N_OSO`: the stab type of a debug-map object-file entry.
const N_OSO: u8 = 0x66;
/// At most this many load commands are walked; a real executable has well under a hundred.
const MAX_LOAD_COMMANDS: u32 = 4096;
/// A universal binary with more slices than this is not one: a Java class file shares the fat magic,
/// and its version fields read as a slice count of 45 or more.
const MAX_FAT_SLICES: u32 = 32;

/// Bounds-checked integer reads in one byte order.
#[derive(Clone, Copy)]
struct Reader<'a> {
    data: &'a [u8],
    big: bool,
}

impl Reader<'_> {
    fn u32(self, at: usize) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.big {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn u64(self, at: usize) -> Option<u64> {
        let bytes: [u8; 8] = self.data.get(at..at.checked_add(8)?)?.try_into().ok()?;
        Some(if self.big {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }
}

/// The byte offsets in `data` of each Mach-O image's debug map: the first `N_OSO` entry of every
/// image (a thin file is one image, a universal file one per slice) that has one. An image whose
/// symbol table, or a universal file whose slice, lies outside the file is reported too, at its load
/// command or slice entry: the gate cannot show that such an image is clean. Anything that is not
/// a Mach-O (or whose header is truncated before any symbol table) gives no offset.
pub(super) fn debug_map_offsets(data: &[u8]) -> Vec<usize> {
    let mut hits = Vec::new();
    match data.get(..4) {
        Some([0xca, 0xfe, 0xba, 0xbe]) => universal(data, false, &mut hits),
        Some([0xca, 0xfe, 0xba, 0xbf]) => universal(data, true, &mut hits),
        _ => hits.extend(thin(data)),
    }
    hits
}

/// A universal (fat) file: its header is big-endian; each slice is a thin image.
fn universal(data: &[u8], wide: bool, hits: &mut Vec<usize>) {
    let read = Reader { data, big: true };
    let Some(count) = read.u32(4) else {
        return;
    };
    if count > MAX_FAT_SLICES {
        return;
    }
    // fat_arch: cputype, cpusubtype, offset, size, align (u32 each); fat_arch_64 widens offset and
    // size to u64 and appends a reserved u32.
    let entry = if wide { 32 } else { 20 };
    for index in 0..count as usize {
        let at = 8 + index * entry;
        let span = if wide {
            read.u64(at + 8).zip(read.u64(at + 16))
        } else {
            read.u32(at + 8)
                .map(u64::from)
                .zip(read.u32(at + 12).map(u64::from))
        };
        let slice = span.and_then(|(offset, size)| {
            let start = usize::try_from(offset).ok()?;
            let end = start.checked_add(usize::try_from(size).ok()?)?;
            Some((start, data.get(start..end)?))
        });
        match slice {
            Some((start, image)) => hits.extend(thin(image).map(|hit| start + hit)),
            None => hits.push(at),
        }
    }
}

/// A thin image: the offset of its first `N_OSO` entry, or of an `LC_SYMTAB` whose tables lie
/// outside the image.
fn thin(data: &[u8]) -> Option<usize> {
    let (big, wide) = match data.get(..4)? {
        [0xcf, 0xfa, 0xed, 0xfe] => (false, true),
        [0xfe, 0xed, 0xfa, 0xcf] => (true, true),
        [0xce, 0xfa, 0xed, 0xfe] => (false, false),
        [0xfe, 0xed, 0xfa, 0xce] => (true, false),
        _ => return None,
    };
    let read = Reader { data, big };
    // mach_header: magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds, flags (+ reserved in
    // mach_header_64); the load commands follow it.
    let commands = read.u32(16)?;
    let mut at: usize = if wide { 32 } else { 28 };
    for _ in 0..commands.min(MAX_LOAD_COMMANDS) {
        let command = read.u32(at)?;
        let size = read.u32(at + 4)? as usize;
        if command == LC_SYMTAB {
            return symbol_table(read, at, wide);
        }
        if size < 8 {
            return None;
        }
        at = at.checked_add(size)?;
    }
    None
}

/// `symtab_command`: cmd, cmdsize, symoff, nsyms, stroff, strsize. `nlist` is 12 bytes and
/// `nlist_64` 16, both with `n_type` at byte 4.
fn symbol_table(read: Reader<'_>, command: usize, wide: bool) -> Option<usize> {
    let entry: usize = if wide { 16 } else { 12 };
    let span = read
        .u32(command + 8)
        .zip(read.u32(command + 12))
        .and_then(|(offset, count)| {
            let start = offset as usize;
            let end = start.checked_add((count as usize).checked_mul(entry)?)?;
            (end <= read.data.len()).then_some((start, count as usize))
        });
    let Some((start, count)) = span else {
        return Some(command);
    };
    (0..count)
        .map(|index| start + index * entry)
        .find(|at| read.data.get(at + 4) == Some(&N_OSO))
}

#[cfg(test)]
/// A minimal 64-bit little-endian Mach-O: the header, one `LC_SYMTAB`, then the symbol table
/// (one `nlist_64` per type in `types`) and a string table holding `names`.
pub(super) fn macho_64(types: &[u8], names: &[u8]) -> Vec<u8> {
    let symoff = 32 + 24;
    let stroff = symoff + 16 * types.len();
    let mut out = Vec::new();
    for word in [0xfeed_facf_u32, 0x0100_000c, 0, 2, 1, 24, 0, 0] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for word in [
        2_u32,
        24,
        symoff as u32,
        types.len() as u32,
        stroff as u32,
        names.len() as u32,
    ] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for (index, n_type) in types.iter().enumerate() {
        out.extend_from_slice(&(index as u32 + 1).to_le_bytes());
        out.extend_from_slice(&[*n_type, 0, 0, 0]);
        out.extend_from_slice(&0_u64.to_le_bytes());
    }
    out.extend_from_slice(names);
    out
}

#[cfg(test)]
mod tests {
    use super::{debug_map_offsets, macho_64};

    #[test]
    fn a_debug_map_entry_is_found_at_its_symbol_offset() {
        // N_SO (0x64), N_OSO (0x66), then an external symbol (N_SECT | N_EXT).
        let image = macho_64(
            &[0x64, 0x66, 0x0f],
            b"\0/Users/anyone/game/target/release/deps/game.o\0",
        );
        assert_eq!(debug_map_offsets(&image), vec![32 + 24 + 16]);
    }

    #[test]
    fn a_stripped_image_and_non_macho_data_have_no_debug_map() {
        assert!(debug_map_offsets(&macho_64(&[0x0f, 0x01], b"\0_main\0")).is_empty());
        assert!(debug_map_offsets(b"\x7fELF/Users/anyone/game.o").is_empty());
        // Truncated before any load command: the string gate still scans it.
        assert!(debug_map_offsets(b"\xcf\xfa\xed\xfe fake mach-o").is_empty());
        assert!(debug_map_offsets(b"").is_empty());
    }

    #[test]
    fn a_symbol_table_outside_the_file_fails_closed() {
        let mut image = macho_64(&[0x66], b"\0x\0");
        image.truncate(32 + 24 + 8);
        assert_eq!(debug_map_offsets(&image), vec![32]);
    }

    #[test]
    fn every_slice_of_a_universal_file_is_checked() {
        let clean = macho_64(&[0x0f], b"\0_main\0");
        let mapped = macho_64(&[0x66], b"\0/Users/anyone/x.o\0");
        let first = 4096_usize;
        let second = first + 4096;
        let mut fat = Vec::new();
        fat.extend_from_slice(&0xcafe_babe_u32.to_be_bytes());
        fat.extend_from_slice(&2_u32.to_be_bytes());
        for (offset, len) in [(first, clean.len()), (second, mapped.len())] {
            for word in [0x0100_000c_u32, 0, offset as u32, len as u32, 12] {
                fat.extend_from_slice(&word.to_be_bytes());
            }
        }
        fat.resize(first, 0);
        fat.extend_from_slice(&clean);
        fat.resize(second, 0);
        fat.extend_from_slice(&mapped);
        assert_eq!(debug_map_offsets(&fat), vec![second + 32 + 24]);
        // A slice past the end of the file is reported at its fat_arch entry.
        fat.truncate(second + 8);
        assert_eq!(debug_map_offsets(&fat), vec![8 + 20]);
    }

    #[test]
    fn a_java_class_file_is_not_a_universal_binary() {
        // magic, minor 0, major 65 (Java 21): a slice count of 65.
        assert!(debug_map_offsets(b"\xca\xfe\xba\xbe\0\0\0\x41\0\0").is_empty());
    }

    #[test]
    fn big_endian_and_32_bit_images_are_read() {
        let mut image = Vec::new();
        for word in [0xfeed_face_u32, 7, 3, 2, 1, 24, 0] {
            image.extend_from_slice(&word.to_be_bytes());
        }
        for word in [2_u32, 24, 28 + 24, 1, 28 + 24 + 12, 4] {
            image.extend_from_slice(&word.to_be_bytes());
        }
        image.extend_from_slice(&1_u32.to_be_bytes());
        image.extend_from_slice(&[0x66, 0, 0, 0]);
        image.extend_from_slice(&0_u32.to_be_bytes());
        image.extend_from_slice(b"\0x\0\0");
        assert_eq!(debug_map_offsets(&image), vec![28 + 24]);
    }
}
