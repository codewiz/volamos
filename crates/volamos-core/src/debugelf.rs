//! Debug information for gdb, built from a hunk executable's own debug
//! hunks and served by `--gdbserver` (see `crates/volamos/src/gdbserver.rs`).
//!
//! gdb can read a hunk executable, but of its debug information it takes
//! only the symbol names (`HUNK_SYMBOL`): the `LINE` blocks that
//! assemblers and SAS/C write are ignored, and so is whatever else SAS/C
//! puts in `HUNK_DEBUG`. Source-level debugging needs DWARF, so this
//! module turns what the loader decodes into a small ELF for gdb to use
//! as the program's symbol file. gdb gets it over the debugging
//! connection (`qXfer:exec-file:read` names it, host I/O reads it), so a
//! plain `target remote` is all the user types.
//!
//! What the ELF holds:
//!
//! - `.text`: the first code hunk, at address 0. A hunk file has no
//!   section addresses; the linker's layout is the hunks one after
//!   another from 0, and the offsets `qOffsets` reports (load address
//!   less that layout) move this section to where volamos loaded it.
//! - `.debug_line`: DWARF 2 line numbers from the hunk's `LINE` blocks,
//!   one file entry per source name. Names are mapped to host paths by
//!   the caller, as the program's volumes and assigns would resolve them,
//!   since gdb has to open the source.
//! - `.debug_info` and `.debug_abbrev`: one compile unit that covers the
//!   code and points at the line table. That is all gdb needs to show
//!   `file:line`, set breakpoints by line and step by line.
//! - `.symtab`: the hunk's `HUNK_SYMBOL` names as functions, sized by
//!   the next symbol. SAS/C prefixes every C name with `_`; when the
//!   table has `_main` and no `main` that prefix is dropped, so that
//!   `break main` works.
//!
//! A file with no `LINE` data gets no ELF: gdb's own reading of the hunk
//! file is then as good as this would be, and a gcc build's symbols
//! (which have no prefix and no line blocks) stay as gdb reads them.
//!
//! The DWARF follows the DWARF 2 standard's section 6 (line number
//! program, version 2 header) and section 7 (compile unit header). The
//! ELF is the minimum gdb accepts: ET_EXEC, EM_68K, big-endian, 32-bit.

use crate::loader::{HunkFile, HunkKind};

const SHT_PROGBITS: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHF_ALLOC_EXEC: u32 = 0x6;
const STT_FUNC_GLOBAL: u8 = 0x12;
const EM_68K: u16 = 4;

/// Builds the ELF, or `None` when the first hunk is not code or has no
/// line information. `source_path` maps a source name as the debug hunk
/// records it (`WORK:src/x.c`) to the path gdb should open.
pub fn build(file: &HunkFile, source_path: &dyn Fn(&str) -> String) -> Option<Vec<u8>> {
    let hunk = file.hunks.first().filter(|h| h.kind == HunkKind::Code)?;
    let code_size = hunk.data.len() as u32;
    let mut lines: Vec<(String, u32, u32)> = hunk
        .line_info()
        .entries()
        .filter(|&(_, _, offset)| offset < code_size)
        .map(|(name, line, offset)| (source_path(name), line, offset))
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines.sort_by_key(|&(_, line, offset)| (offset, line));

    let comp_name = lines[0].0.clone();
    let comp_dir = std::path::Path::new(&comp_name)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|p| !p.is_empty())
        .unwrap_or(".")
        .to_string();

    let (abbrev, info) = debug_info(&comp_name, &comp_dir, code_size);
    let line = line_program(&lines, code_size);
    let (symtab, strtab) = symbols(hunk.symbol_table().entries(), code_size);
    Some(write_elf(
        &hunk.data, &abbrev, &info, &line, &symtab, &strtab,
    ))
}

fn uleb(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn sleb(mut value: i32, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        let done = (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            return;
        }
    }
}

fn cstr(text: &str, out: &mut Vec<u8>) {
    // UTF-8, as the host paths gdb opens are; Amiga names were decoded
    // to `String` by the loader already.
    out.extend(text.as_bytes());
    out.push(0);
}

/// `.debug_line`: a DWARF 2 line number program for `lines`, which are
/// `(path, line, offset)` sorted by offset.
fn line_program(lines: &[(String, u32, u32)], code_size: u32) -> Vec<u8> {
    let mut files: Vec<&str> = Vec::new();
    for (name, _, _) in lines {
        if !files.contains(&name.as_str()) {
            files.push(name);
        }
    }
    // minimum_instruction_length 1, default_is_stmt 1, line_base -5,
    // line_range 14, opcode_base 10 and the lengths of opcodes 1 to 9.
    let mut tail = vec![1, 1, (-5i8) as u8, 14, 10, 0, 1, 1, 1, 1, 0, 0, 0, 1];
    tail.push(0); // no include directories
    for name in &files {
        cstr(name, &mut tail);
        tail.extend([0, 0, 0]); // directory, mtime, length: unknown
    }
    tail.push(0);

    let mut program = vec![0, 5, 2, 0, 0, 0, 0]; // DW_LNE_set_address 0
    let (mut address, mut line, mut current_file) = (0u32, 1u32, 1usize);
    for (name, number, offset) in lines {
        let index = files.iter().position(|f| f == name).unwrap_or(0) + 1;
        if index != current_file {
            program.push(4); // DW_LNS_set_file
            uleb(index as u32, &mut program);
            current_file = index;
        }
        if *offset != address {
            program.push(2); // DW_LNS_advance_pc
            uleb(offset - address, &mut program);
            address = *offset;
        }
        if *number != line {
            program.push(3); // DW_LNS_advance_line
            sleb((*number as i64 - line as i64) as i32, &mut program);
            line = *number;
        }
        program.push(1); // DW_LNS_copy
    }
    program.push(2);
    uleb(code_size.saturating_sub(address), &mut program);
    program.extend([0, 1, 1]); // DW_LNE_end_sequence

    let mut body = 2u16.to_be_bytes().to_vec();
    body.extend((tail.len() as u32).to_be_bytes());
    body.extend(tail);
    body.extend(program);
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend(body);
    out
}

/// `.debug_abbrev` and `.debug_info`: one compile unit, with a name, the
/// directory it was built in, the code's address range, and the line
/// table at offset 0 of `.debug_line`.
fn debug_info(name: &str, comp_dir: &str, code_size: u32) -> (Vec<u8>, Vec<u8>) {
    // Abbreviation 1: DW_TAG_compile_unit, no children, with
    // DW_AT_name, comp_dir (strings), low_pc, high_pc (addresses),
    // stmt_list (4 bytes) and language (1 byte).
    let abbrev = vec![
        1, 0x11, 0, 0x03, 0x08, 0x1B, 0x08, 0x11, 0x01, 0x12, 0x01, 0x10, 0x06, 0x13, 0x0B, 0, 0, 0,
    ];
    let mut body = 2u16.to_be_bytes().to_vec(); // version
    body.extend(0u32.to_be_bytes()); // abbrev offset
    body.push(4); // address size
    body.push(1); // abbreviation 1
    cstr(name, &mut body);
    cstr(comp_dir, &mut body);
    body.extend(0u32.to_be_bytes());
    body.extend(code_size.to_be_bytes());
    body.extend(0u32.to_be_bytes()); // stmt_list
    body.push(1); // DW_LANG_C89
    let mut info = (body.len() as u32).to_be_bytes().to_vec();
    info.extend(body);
    (abbrev, info)
}

/// The symbol table and its strings, from the hunk's symbols.
fn symbols(table: &[(String, u32)], code_size: u32) -> (Vec<u8>, Vec<u8>) {
    let has = |name: &str| table.iter().any(|(n, _)| n == name);
    let strip = has("_main") && !has("main");
    // A name that would collide with another symbol keeps its prefix.
    let stripped = |name: &str| -> String {
        match name.strip_prefix('_') {
            Some(rest) if strip && !rest.is_empty() && !has(rest) => rest.to_string(),
            _ => name.to_string(),
        }
    };
    let mut symtab = vec![0u8; 16];
    let mut strtab = vec![0u8];
    for (i, (name, value)) in table.iter().enumerate() {
        if *value >= code_size {
            continue;
        }
        let end = table
            .get(i + 1)
            .map_or(code_size, |(_, v)| (*v).min(code_size));
        let shown = stripped(name);
        symtab.extend((strtab.len() as u32).to_be_bytes());
        symtab.extend(value.to_be_bytes());
        symtab.extend(end.saturating_sub(*value).to_be_bytes());
        symtab.extend([STT_FUNC_GLOBAL, 0, 0, 1]); // info, other, section 1 (.text)
        cstr(&shown, &mut strtab);
    }
    (symtab, strtab)
}

/// One ELF section to write: its name, type, flags, content, and the
/// `link`, `info` and entry size fields of its header.
struct Section<'a> {
    name: &'a str,
    kind: u32,
    flags: u32,
    content: &'a [u8],
    link: u32,
    info: u32,
    entsize: u32,
}

fn write_elf(
    code: &[u8],
    abbrev: &[u8],
    info: &[u8],
    line: &[u8],
    symtab: &[u8],
    strtab: &[u8],
) -> Vec<u8> {
    let plain = |name, content| Section {
        name,
        kind: SHT_PROGBITS,
        flags: 0,
        content,
        link: 0,
        info: 0,
        entsize: 0,
    };
    let sections = [
        Section {
            flags: SHF_ALLOC_EXEC,
            ..plain(".text", code)
        },
        plain(".debug_abbrev", abbrev),
        plain(".debug_info", info),
        plain(".debug_line", line),
        // The symbols' strings are section 6; the first symbol that is
        // not local is 1, after the null one.
        Section {
            kind: SHT_SYMTAB,
            link: 6,
            info: 1,
            entsize: 16,
            ..plain(".symtab", symtab)
        },
        Section {
            kind: SHT_STRTAB,
            ..plain(".strtab", strtab)
        },
    ];
    let mut names = vec![0u8];
    let mut name_at = Vec::new();
    for section in &sections {
        name_at.push(names.len() as u32);
        cstr(section.name, &mut names);
    }
    let shstrtab_name = names.len() as u32;
    cstr(".shstrtab", &mut names);

    let mut out = vec![0u8; 52];
    let mut headers = vec![[0u32; 10]];
    let place = |out: &mut Vec<u8>, content: &[u8]| {
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        let at = out.len() as u32;
        out.extend(content);
        at
    };
    for (section, &name) in sections.iter().zip(&name_at) {
        let at = place(&mut out, section.content);
        headers.push([
            name,
            section.kind,
            section.flags,
            0,
            at,
            section.content.len() as u32,
            section.link,
            section.info,
            1,
            section.entsize,
        ]);
    }
    let at = place(&mut out, &names);
    headers.push([
        shstrtab_name,
        SHT_STRTAB,
        0,
        0,
        at,
        names.len() as u32,
        0,
        0,
        1,
        0,
    ]);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    let shoff = out.len() as u32;
    for header in &headers {
        out.extend(header.iter().flat_map(|w| w.to_be_bytes()));
    }

    let mut ident = vec![0x7F, b'E', b'L', b'F', 1, 2, 1, 0];
    ident.extend([0u8; 8]);
    ident.extend(2u16.to_be_bytes()); // ET_EXEC
    ident.extend(EM_68K.to_be_bytes());
    ident.extend(1u32.to_be_bytes()); // version
    ident.extend(0u32.to_be_bytes()); // entry
    ident.extend(0u32.to_be_bytes()); // phoff
    ident.extend(shoff.to_be_bytes());
    ident.extend(0u32.to_be_bytes()); // flags
    ident.extend(52u16.to_be_bytes()); // ehsize
    ident.extend([0u8; 4]); // phentsize, phnum
    ident.extend(40u16.to_be_bytes()); // shentsize
    ident.extend((headers.len() as u16).to_be_bytes());
    ident.extend((headers.len() as u16 - 1).to_be_bytes()); // shstrndx: the last
    out[..52].copy_from_slice(&ident);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::{Hunk, HunkMemory};

    /// A `LINE` payload: the base word, the tag, the name's length in
    /// longwords and the name, and `(line, offset)` pairs, each with
    /// the dummy top byte that real assemblers leave in (see
    /// `loader.rs`).
    fn line_block(name: &str, pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut padded = name.as_bytes().to_vec();
        padded.resize(padded.len().div_ceil(4) * 4, 0);
        let mut out = 0u32.to_be_bytes().to_vec();
        out.extend(b"LINE");
        out.extend(((padded.len() / 4) as u32).to_be_bytes());
        out.extend(padded);
        for &(line, offset) in pairs {
            out.extend((0x0100_0000 | line).to_be_bytes());
            out.extend(offset.to_be_bytes());
        }
        out
    }

    fn symbol_block(symbols: &[(&str, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, value) in symbols {
            let mut padded = name.as_bytes().to_vec();
            padded.resize(padded.len().div_ceil(4) * 4, 0);
            out.extend(((padded.len() / 4) as u32).to_be_bytes());
            out.extend(padded);
            out.extend(value.to_be_bytes());
        }
        out.extend(0u32.to_be_bytes());
        out
    }

    fn hunk(kind: HunkKind, code: usize, lines: Vec<Vec<u8>>, symbols: Vec<Vec<u8>>) -> Hunk {
        Hunk {
            kind,
            data: (0..code as u8).collect(),
            reserved_size: code,
            memory: HunkMemory::Any,
            relocs: Vec::new(),
            debug_blocks: lines,
            symbol_blocks: symbols,
        }
    }

    fn file(h: Hunk) -> HunkFile {
        HunkFile {
            hunks: vec![h],
            overlay: None,
        }
    }

    fn identity(name: &str) -> String {
        name.to_string()
    }

    /// The sections of an ELF built here, by name.
    fn sections(elf: &[u8]) -> Vec<(String, u32, u32, Vec<u8>)> {
        let u32_at = |at: usize| u32::from_be_bytes(elf[at..at + 4].try_into().unwrap());
        let shoff = u32_at(32) as usize;
        let count = u16::from_be_bytes(elf[48..50].try_into().unwrap()) as usize;
        let last = shoff + 40 * (count - 1);
        let names = &elf[u32_at(last + 16) as usize..][..u32_at(last + 20) as usize];
        (0..count)
            .map(|i| {
                let h = shoff + 40 * i;
                let name_at = u32_at(h) as usize;
                let name_end = names[name_at..].iter().position(|&b| b == 0).unwrap();
                let name = String::from_utf8(names[name_at..name_at + name_end].to_vec()).unwrap();
                let content = elf[u32_at(h + 16) as usize..][..u32_at(h + 20) as usize].to_vec();
                (name, u32_at(h + 4), u32_at(h + 8), content)
            })
            .collect()
    }

    fn section<'a>(all: &'a [(String, u32, u32, Vec<u8>)], name: &str) -> &'a [u8] {
        &all.iter().find(|s| s.0 == name).unwrap().3
    }

    /// Runs the line program the way a debugger does, for the opcodes
    /// this module writes, and returns `(file name, line, address)`.
    fn decode_lines(debug_line: &[u8]) -> Vec<(String, u32, u32)> {
        let header_length = u32::from_be_bytes(debug_line[6..10].try_into().unwrap()) as usize;
        let tail = &debug_line[10..10 + header_length];
        let mut files = Vec::new();
        let mut at = 5 + 9 + 1; // five fixed fields, nine opcode lengths, the empty directory table
        while tail[at] != 0 {
            let end = at + tail[at..].iter().position(|&b| b == 0).unwrap();
            files.push(String::from_utf8(tail[at..end].to_vec()).unwrap());
            at = end + 1 + 3;
        }
        let program = &debug_line[10 + header_length..];
        let (mut i, mut address, mut line, mut file) = (0, 0u32, 1i64, 1usize);
        let mut out = Vec::new();
        let read_uleb = |i: &mut usize| {
            let mut value = 0u32;
            let mut shift = 0;
            loop {
                let b = program[*i];
                *i += 1;
                value |= u32::from(b & 0x7F) << shift;
                shift += 7;
                if b & 0x80 == 0 {
                    return value;
                }
            }
        };
        while i < program.len() {
            let op = program[i];
            i += 1;
            match op {
                0 => {
                    let len = program[i] as usize;
                    let sub = program[i + 1];
                    if sub == 2 {
                        address = u32::from_be_bytes(program[i + 2..i + 6].try_into().unwrap());
                    }
                    i += 1 + len;
                    if sub == 1 {
                        out.push(("end".to_string(), 0, address));
                    }
                }
                1 => out.push((files[file - 1].clone(), line as u32, address)),
                2 => address += read_uleb(&mut i),
                3 => {
                    let mut value = 0i64;
                    let mut shift = 0;
                    loop {
                        let b = program[i];
                        i += 1;
                        value |= i64::from(b & 0x7F) << shift;
                        shift += 7;
                        if b & 0x80 == 0 {
                            if b & 0x40 != 0 {
                                value -= 1 << shift;
                            }
                            break;
                        }
                    }
                    line += value;
                }
                4 => file = read_uleb(&mut i) as usize,
                other => panic!("unexpected opcode {other}"),
            }
        }
        out
    }

    #[test]
    fn line_blocks_become_a_dwarf_line_table_with_the_code_as_text() {
        let f = file(hunk(
            HunkKind::Code,
            32,
            vec![line_block("WORK:a.c", &[(3, 0), (4, 8), (10, 20)])],
            vec![],
        ));
        let elf = build(&f, &identity).expect("a hunk with line info gets an ELF");
        assert_eq!(&elf[..4], b"\x7fELF");
        let all = sections(&elf);
        assert_eq!(section(&all, ".text"), f.hunks[0].data.as_slice());
        assert_eq!(
            decode_lines(section(&all, ".debug_line")),
            vec![
                ("WORK:a.c".to_string(), 3, 0),
                ("WORK:a.c".to_string(), 4, 8),
                ("WORK:a.c".to_string(), 10, 20),
                ("end".to_string(), 0, 32),
            ]
        );
    }

    #[test]
    fn the_line_numbers_ignore_the_dummy_top_byte_and_may_go_backwards() {
        let f = file(hunk(
            HunkKind::Code,
            16,
            vec![line_block("a.c", &[(100, 0), (7, 4), (100, 8)])],
            vec![],
        ));
        let all = sections(&build(&f, &identity).unwrap());
        let lines: Vec<u32> = decode_lines(section(&all, ".debug_line"))
            .iter()
            .map(|l| l.1)
            .collect();
        assert_eq!(lines, vec![100, 7, 100, 0]);
    }

    #[test]
    fn each_source_file_has_one_entry_and_names_are_mapped_to_host_paths() {
        let f = file(hunk(
            HunkKind::Code,
            16,
            vec![
                line_block("WORK:a.c", &[(1, 0), (3, 8)]),
                line_block("WORK:inc.h", &[(5, 4)]),
            ],
            vec![],
        ));
        let host = |n: &str| n.replace("WORK:", "/home/me/work/");
        let all = sections(&build(&f, &host).unwrap());
        let lines = decode_lines(section(&all, ".debug_line"));
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.0.as_str(), l.1, l.2))
                .collect::<Vec<_>>(),
            vec![
                ("/home/me/work/a.c", 1, 0),
                ("/home/me/work/inc.h", 5, 4),
                ("/home/me/work/a.c", 3, 8),
                ("end", 0, 16),
            ]
        );
        // The compile unit's directory is the first source's.
        let info = section(&all, ".debug_info");
        let text = String::from_utf8_lossy(info);
        assert!(
            text.contains("/home/me/work/a.c") && text.contains("/home/me/work"),
            "{text:?}"
        );
    }

    #[test]
    fn entries_past_the_end_of_the_code_are_dropped() {
        let f = file(hunk(
            HunkKind::Code,
            8,
            vec![line_block("a.c", &[(1, 0), (2, 8), (3, 40)])],
            vec![],
        ));
        let all = sections(&build(&f, &identity).unwrap());
        assert_eq!(
            decode_lines(section(&all, ".debug_line")).len(),
            2,
            "line 1, and the end"
        );
    }

    #[test]
    fn a_file_without_line_info_or_with_data_first_gets_no_elf() {
        let none = file(hunk(
            HunkKind::Code,
            8,
            vec![],
            vec![symbol_block(&[("_main", 0)])],
        ));
        assert!(
            build(&none, &identity).is_none(),
            "symbols alone: gdb's own reading is as good"
        );
        let data = file(hunk(
            HunkKind::Data,
            8,
            vec![line_block("a.c", &[(1, 0)])],
            vec![],
        ));
        assert!(build(&data, &identity).is_none());
    }

    #[test]
    fn symbols_become_functions_sized_by_the_next_one_and_sas_c_underscores_are_dropped() {
        let f = file(hunk(
            HunkKind::Code,
            40,
            vec![line_block("a.c", &[(1, 0)])],
            vec![symbol_block(&[
                ("_main", 0),
                ("_helper", 16),
                ("__startup", 28),
            ])],
        ));
        let all = sections(&build(&f, &identity).unwrap());
        let symtab = section(&all, ".symtab");
        let strtab = section(&all, ".strtab");
        let name = |at: u32| {
            let s = &strtab[at as usize..];
            String::from_utf8(s[..s.iter().position(|&b| b == 0).unwrap()].to_vec()).unwrap()
        };
        let rows: Vec<(String, u32, u32)> = symtab[16..]
            .chunks(16)
            .map(|r| {
                let w = |i: usize| u32::from_be_bytes(r[i..i + 4].try_into().unwrap());
                (name(w(0)), w(4), w(8))
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("main".into(), 0, 16),
                ("helper".into(), 16, 12),
                ("_startup".into(), 28, 12)
            ]
        );
    }

    #[test]
    fn a_stripped_name_that_collides_keeps_its_prefix_and_host_paths_stay_utf8() {
        let f = file(hunk(
            HunkKind::Code,
            16,
            vec![line_block("a.c", &[(1, 0)])],
            vec![symbol_block(&[("_main", 0), ("_foo", 4), ("foo", 8)])],
        ));
        let host = |_: &str| "/Users/jos\u{e9}/a.c".to_string();
        let all = sections(&build(&f, &host).unwrap());
        let strtab = String::from_utf8(section(&all, ".strtab").to_vec()).unwrap();
        assert!(strtab.contains("\0main\0_foo\0foo\0"), "{strtab:?}");
        let info = String::from_utf8(section(&all, ".debug_info").to_vec());
        assert!(
            info.unwrap().contains("jos\u{e9}"),
            "valid UTF-8, not Latin-1"
        );
    }

    #[test]
    fn names_stay_as_written_when_there_is_no_sas_c_main() {
        let f = file(hunk(
            HunkKind::Code,
            16,
            vec![line_block("a.c", &[(1, 0)])],
            vec![symbol_block(&[("main", 0), ("_x", 8)])],
        ));
        let all = sections(&build(&f, &identity).unwrap());
        assert!(section(&all, ".strtab").windows(3).any(|w| w == b"_x\0"));
    }

    #[test]
    fn the_section_names_table_is_last_as_the_header_says() {
        let f = file(hunk(
            HunkKind::Code,
            8,
            vec![line_block("a.c", &[(1, 0)])],
            vec![],
        ));
        let all = sections(&build(&f, &identity).unwrap());
        assert_eq!(all.last().unwrap().0, ".shstrtab");
        assert_eq!(all[0].0, "", "section 0 is the null section");
    }
}
