// SPDX-License-Identifier: MPL-2.0
// Portions copied from Direct Order 27 (shell-regia/game/src/stack_dump.rs,
// commit d6ed37677, regia-absorb-1), ADR-8012; adapted under ADR-8156.
//! Adapted ELF symbol-table lookup from DO27 stack_dump.rs:198-287,
//! d6ed37677 (regia-absorb-1), owner-authorized P-08 copy-and-adapt, class P3.
//! Adaptations: bounded checked indexes, PT_LOAD address translation, no subprocesses.

use super::{SampleOutcome, ThreadSample};
use std::collections::BTreeMap;
use std::os::unix::fs::FileExt;

struct Module {
    start: usize,
    end: usize,
    base: usize,
    path: String,
}

fn modules() -> Vec<Module> {
    let text = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let mut out = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(_perms), Some(offset), Some(_dev), Some(_inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let path = fields.collect::<Vec<_>>().join(" ");
        if !path.starts_with('/') {
            continue;
        }
        let Some((a, b)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end), Ok(offset)) = (
            usize::from_str_radix(a, 16),
            usize::from_str_radix(b, 16),
            usize::from_str_radix(offset, 16),
        ) else {
            continue;
        };
        let Some(base) = start.checked_sub(offset) else {
            continue;
        };
        out.push(Module {
            start,
            end,
            base,
            path,
        });
    }
    out
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<usize> {
    Some(u16::from_le_bytes(bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?) as usize)
}
fn u32_at(bytes: &[u8], offset: usize) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?) as usize)
}
fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

struct Symbols {
    loads: Vec<ExecutableLoad>,
    functions: Vec<(usize, usize, String)>,
}

struct ExecutableLoad {
    file_offset: usize,
    file_size: usize,
    virtual_address: usize,
}

impl ExecutableLoad {
    fn address(&self, file_offset: usize) -> Option<usize> {
        let delta = file_offset.checked_sub(self.file_offset)?;
        if delta >= self.file_size {
            return None;
        }
        self.virtual_address.checked_add(delta)
    }
}

fn elf_functions(path: &str, max_bytes: usize, max_name_bytes: usize) -> Option<Symbols> {
    let file = std::fs::File::open(path).ok()?;
    let file_size = file.metadata().ok()?.len();
    let read = |offset: u64, len: usize| -> Option<Vec<u8>> {
        if len > max_bytes || offset.checked_add(len as u64)? > file_size {
            return None;
        }
        let mut buffer = Vec::new();
        regia_core::memory::fallible(|| buffer.try_reserve_exact(len)).ok()?;
        buffer.resize(len, 0);
        file.read_exact_at(&mut buffer, offset).ok()?;
        Some(buffer)
    };
    let head = read(0, 64)?;
    if &head[..4] != b"\x7fELF" || head[4] != 2 || head[5] != 1 {
        return None;
    }
    if ![2, 3].contains(&u16_at(&head, 16)?) {
        return None;
    }
    let program_size = u16_at(&head, 54)?;
    if program_size < 56 {
        return None;
    }
    let programs = read(u64_at(&head, 32)?, program_size.checked_mul(u16_at(&head, 56)?)?)?;
    let mut loads = Vec::new();
    for program in programs.chunks(program_size) {
        // Only executable PT_LOAD bytes can contain a sampled instruction.
        if u32_at(program, 0)? != 1 || u32_at(program, 4)? & 1 == 0 {
            continue;
        }
        let offset = u64_at(program, 8)?;
        let size = u64_at(program, 32)?;
        if size > u64_at(program, 40)? || offset.checked_add(size)? > file_size {
            return None;
        }
        loads.push(ExecutableLoad {
            file_offset: usize::try_from(offset).ok()?,
            file_size: usize::try_from(size).ok()?,
            virtual_address: usize::try_from(u64_at(program, 16)?).ok()?,
        });
    }
    let (offset, entry_size, count) = (u64_at(&head, 40)?, u16_at(&head, 58)?, u16_at(&head, 60)?);
    if entry_size < 64 || count == 0 {
        return None;
    }
    let table = read(offset, entry_size.checked_mul(count)?)?;
    let section = |index: usize| -> Option<(usize, u64, usize, usize, usize)> {
        if index >= count {
            return None;
        }
        let start = index.checked_mul(entry_size)?;
        let section = table.get(start..start.checked_add(64)?)?;
        Some((
            u32_at(section, 4)?,
            u64_at(section, 24)?,
            usize::try_from(u64_at(section, 32)?).ok()?,
            u32_at(section, 40)?,
            usize::try_from(u64_at(section, 56)?).ok()?,
        ))
    };
    let symbols = (0..count)
        .filter_map(section)
        .find(|s| s.0 == 2)
        .or_else(|| (0..count).filter_map(section).find(|s| s.0 == 11))?;
    if symbols.4 != 24 || !symbols.2.is_multiple_of(24) {
        return None;
    }
    let names = section(symbols.3)?;
    if names.0 != 3 {
        return None;
    }
    let (bytes, strings) = (read(symbols.1, symbols.2)?, read(names.1, names.2)?);
    let mut functions = Vec::new();
    let mut name_budget = max_bytes;
    for sym in bytes.as_chunks::<24>().0 {
        let (name, info, value, size) = (
            u32_at(sym, 0)?,
            sym[4],
            usize::try_from(u64_at(sym, 8)?).ok()?,
            usize::try_from(u64_at(sym, 16)?).ok()?,
        );
        if info & 0xf != 2 || value == 0 || name >= strings.len() || u16_at(sym, 6)? == 0 {
            continue;
        }
        if name_budget == 0 || max_name_bytes == 0 {
            break;
        }
        let length = (strings.len() - name).min(max_name_bytes).min(name_budget);
        let tail = &strings[name..name + length];
        let Some(end) = tail.iter().position(|&byte| byte == 0) else {
            name_budget -= length;
            continue;
        };
        name_budget -= end + 1;
        functions.push((value, size, String::from_utf8_lossy(&tail[..end]).into_owned()));
    }
    functions.sort_unstable_by_key(|function| function.0);
    Some(Symbols { loads, functions })
}

fn function_at(functions: &[(usize, usize, String)], offset: usize) -> Option<(usize, &str, usize)> {
    let index = functions
        .partition_point(|function| function.0 <= offset)
        .checked_sub(1)?;
    let (start, size, name) = &functions[index];
    let delta = offset.checked_sub(*start)?;
    // A zero-sized symbol has no known extent; label only its exact address.
    (delta < *size || (*size == 0 && delta == 0)).then_some((*start, name.as_str(), delta))
}

pub(super) fn symbolize(threads: &mut [ThreadSample], max_bytes: usize, max_name_bytes: usize) {
    use std::fmt::Write;
    let maps = modules();
    let mut addresses = BTreeMap::new();
    for thread in threads.iter() {
        if let SampleOutcome::Captured(frames) = &thread.outcome {
            for &ip in frames {
                addresses.entry(ip).or_insert_with(String::new);
            }
        }
    }
    // One module's symbol tables at a time, not an entire process worth of tables.
    let mut paths: Vec<_> = maps.iter().map(|module| module.path.as_str()).collect();
    paths.sort_unstable();
    paths.dedup();
    for path in paths {
        let relevant: Vec<_> = addresses
            .keys()
            .copied()
            .filter_map(|ip| {
                maps.iter()
                    .find(|module| {
                        module.path == path
                            && ip.saturating_sub(1) >= module.start
                            && ip.saturating_sub(1) < module.end
                    })
                    .map(|module| (ip, ip.saturating_sub(1).saturating_sub(module.base)))
            })
            .collect();
        if relevant.is_empty() {
            continue;
        }
        let symbols = elf_functions(path, max_bytes, max_name_bytes);
        for (ip, relative) in relevant {
            // /proc/maps supplies a file offset, not an ELF virtual address.
            // PT_LOAD p_vaddr and p_offset can differ even in a PIE (e.g. lld).
            let address = symbols
                .as_ref()
                .and_then(|s| s.loads.iter().find_map(|load| load.address(relative)));
            let symbol = symbols
                .as_ref()
                .and_then(|s| address.and_then(|addr| function_at(&s.functions, addr)));
            let label = super::format_frame_label(path, address, relative, ip, symbol);
            addresses.insert(ip, label);
        }
    }
    for thread in threads {
        if let SampleOutcome::Captured(frames) = &thread.outcome {
            for (index, ip) in frames.iter().enumerate() {
                let label = addresses
                    .get(ip)
                    .filter(|label| !label.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("{ip:#x}"));
                let _ = writeln!(thread.stack, "  #{index:<2} {label}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack_sampling::format_frame_label;
    use std::io;

    #[test]
    fn elf_load_virtual_addresses_are_not_assumed_to_equal_file_offsets() {
        // Linker layout from the acceptance failure: executable bytes start one
        // page later in virtual-address space than their offset in the file.
        for virtual_address in [0xa473d0, 0x40a473d0] {
            let load = ExecutableLoad {
                file_offset: 0xa463d0,
                file_size: 0xcbff0,
                virtual_address,
            };
            assert_eq!(load.address(0xa487ff), Some(virtual_address + 0x242f));
            assert_eq!(load.address(0xa463cf), None);
            assert_eq!(load.address(0xb123c0), None);
        }
        let overflowing = ExecutableLoad {
            file_offset: 0,
            file_size: 2,
            virtual_address: usize::MAX,
        };
        assert_eq!(overflowing.address(1), None);
    }

    #[test]
    fn malformed_elf_link_and_table_bounds_are_rejected() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("stack-elf");
        let path = dir.join("bad.elf");
        let mut bytes = vec![0; 192];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[16..18].copy_from_slice(&3u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[40..48].copy_from_slice(&64u64.to_le_bytes());
        bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
        bytes[60..62].copy_from_slice(&2u16.to_le_bytes());
        bytes[68..72].copy_from_slice(&2u32.to_le_bytes());
        bytes[104..108].copy_from_slice(&u32::MAX.to_le_bytes());
        bytes[120..128].copy_from_slice(&24u64.to_le_bytes());
        regia_test_utils::write_atomic(&path, &bytes)?;
        assert!(elf_functions(path.to_str().expect("test fixture"), 1024, 64).is_none());
        assert!(elf_functions(path.to_str().expect("test fixture"), 32, 64).is_none());
        assert_eq!(u64_at(&bytes, usize::MAX), None);
        Ok(())
    }

    /// Builds a minimal valid ELF64 fixture containing one executable PT_LOAD and two function
    /// symbols: one mangled Rust symbol and one plain unmangled C symbol.
    fn write_fixture_elf(path: &std::path::Path) -> io::Result<()> {
        let mut strtab = Vec::new();
        strtab.push(0);
        let mangled_off = strtab.len() as u32;
        strtab.extend_from_slice(b"_ZN10regia_core7example11fixture_fn17h0123456789abcdefE\0");
        let plain_off = strtab.len() as u32;
        strtab.extend_from_slice(b"plain_c_fixture\0");

        let mut symtab = Vec::new();
        symtab.extend_from_slice(&[0u8; 24]); // STN_UNDEF
        // Mangled Rust function symbol at vaddr 0x401020, size 0x40
        let mut sym1 = [0u8; 24];
        sym1[0..4].copy_from_slice(&mangled_off.to_le_bytes());
        sym1[4] = (1 << 4) | 2; // STB_GLOBAL | STT_FUNC
        sym1[6..8].copy_from_slice(&1u16.to_le_bytes()); // st_shndx != 0
        sym1[8..16].copy_from_slice(&0x401020u64.to_le_bytes());
        sym1[16..24].copy_from_slice(&0x40u64.to_le_bytes());
        symtab.extend_from_slice(&sym1);
        // Unmangled C function symbol at vaddr 0x401080, size 0x20
        let mut sym2 = [0u8; 24];
        sym2[0..4].copy_from_slice(&plain_off.to_le_bytes());
        sym2[4] = (1 << 4) | 2; // STB_GLOBAL | STT_FUNC
        sym2[6..8].copy_from_slice(&1u16.to_le_bytes());
        sym2[8..16].copy_from_slice(&0x401080u64.to_le_bytes());
        sym2[16..24].copy_from_slice(&0x20u64.to_le_bytes());
        symtab.extend_from_slice(&sym2);

        let ph_off: u64 = 64;
        let ph_size: u16 = 56;
        let sh_off: u64 = ph_off + u64::from(ph_size);
        let sh_size: u16 = 64;
        let sh_count: u16 = 3; // null, symtab, strtab
        let symtab_off: u64 = sh_off + u64::from(sh_size) * u64::from(sh_count);
        let strtab_off: u64 = symtab_off + symtab.len() as u64;
        let load_file_off: u64 = 0x1000;
        let load_size: u64 = 0x200;

        let mut bytes = vec![0u8; (load_file_off + load_size) as usize];
        // ELF64 header
        bytes[0..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2; // ELFCLASS64
        bytes[5] = 1; // ELFDATA2LSB
        bytes[6] = 1; // EV_CURRENT
        bytes[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        bytes[32..40].copy_from_slice(&ph_off.to_le_bytes());
        bytes[40..48].copy_from_slice(&sh_off.to_le_bytes());
        bytes[54..56].copy_from_slice(&ph_size.to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum = 1
        bytes[58..60].copy_from_slice(&sh_size.to_le_bytes());
        bytes[60..62].copy_from_slice(&sh_count.to_le_bytes());

        // PT_LOAD executable: p_offset=0x1000, p_vaddr=0x401000, p_filesz=0x200, p_memsz=0x200
        let ph = &mut bytes[ph_off as usize..(ph_off as usize + ph_size as usize)];
        ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        ph[4..8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
        ph[8..16].copy_from_slice(&load_file_off.to_le_bytes());
        ph[16..24].copy_from_slice(&0x401000u64.to_le_bytes());
        ph[32..40].copy_from_slice(&load_size.to_le_bytes());
        ph[40..48].copy_from_slice(&load_size.to_le_bytes());

        // Section 1: SHT_SYMTAB (type 2), sh_link = 2 (strtab), sh_entsize = 24
        let s1_start = sh_off as usize + sh_size as usize;
        let s1 = &mut bytes[s1_start..s1_start + sh_size as usize];
        s1[4..8].copy_from_slice(&2u32.to_le_bytes());
        s1[24..32].copy_from_slice(&symtab_off.to_le_bytes());
        s1[32..40].copy_from_slice(&(symtab.len() as u64).to_le_bytes());
        s1[40..44].copy_from_slice(&2u32.to_le_bytes());
        s1[56..64].copy_from_slice(&24u64.to_le_bytes());

        // Section 2: SHT_STRTAB (type 3)
        let s2_start = sh_off as usize + 2 * sh_size as usize;
        let s2 = &mut bytes[s2_start..s2_start + sh_size as usize];
        s2[4..8].copy_from_slice(&3u32.to_le_bytes());
        s2[24..32].copy_from_slice(&strtab_off.to_le_bytes());
        s2[32..40].copy_from_slice(&(strtab.len() as u64).to_le_bytes());

        bytes[symtab_off as usize..symtab_off as usize + symtab.len()].copy_from_slice(&symtab);
        bytes[strtab_off as usize..strtab_off as usize + strtab.len()].copy_from_slice(&strtab);

        regia_test_utils::write_atomic(path, &bytes)
    }

    /// KI-CR-005: a hang report frame stores a symbol address for the offline resolver and labels
    /// a mangled ELF symbol name as unresolved.
    #[test]
    fn ki_cr_005_hang_report_stores_symbol_address_and_labels_mangled_unresolved() -> io::Result<()> {
        let dir = regia_test_utils::TempDir::new("ki-cr-005-elf");
        let path = dir.join("fixture.elf");
        write_fixture_elf(&path)?;
        let path_str = path.to_str().expect("utf8 path");
        let symbols = elf_functions(path_str, 1024 * 1024, 1024).expect("parsed fixture ELF");
        // Verify the fixture ELF maps file offset 0x1030 -> vaddr 0x401030 inside the mangled fn.
        let address = symbols
            .loads
            .iter()
            .find_map(|load| load.address(0x1030))
            .expect("vaddr");
        assert_eq!(address, 0x401030);
        let mangled_sym = function_at(&symbols.functions, address);
        let label = format_frame_label(path_str, Some(address), 0x1030, 0x7f00_0040_1031, mangled_sym);
        assert!(
            label.contains("unresolved") && label.contains("+0x401030") && label.contains("sym=0x401020"),
            "mangled ELF frame must store symbol address and label mangled name unresolved: {label}"
        );

        let plain_addr = symbols
            .loads
            .iter()
            .find_map(|load| load.address(0x1088))
            .expect("plain vaddr");
        let plain_sym = function_at(&symbols.functions, plain_addr);
        let plain_label = format_frame_label(path_str, Some(plain_addr), 0x1088, 0x7f00_0040_1089, plain_sym);
        assert!(
            plain_label.contains("plain_c_fixture+0x8")
                && plain_label.contains("sym=0x401080")
                && !plain_label.contains("unresolved"),
            "plain C fixture symbol must stay resolved with its symbol address: {plain_label}"
        );

        let unmapped_sym = function_at(&symbols.functions, 0x401180);
        assert!(unmapped_sym.is_none());
        let stripped_label =
            format_frame_label(path_str, Some(0x401180), 0x1180, 0x7f00_0040_1181, unmapped_sym);
        assert!(
            stripped_label.contains("+0x401180") && stripped_label.contains("unresolved"),
            "stripped frame must keep offline address and unresolved label: {stripped_label}"
        );
        Ok(())
    }
}
