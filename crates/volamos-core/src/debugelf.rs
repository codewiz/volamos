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
//! - `.text`: the code hunk, at address 0. A hunk file has no
//!   section addresses; the linker's layout is the hunks one after
//!   another from 0, and the offsets `qOffsets` reports (load address
//!   less that layout) move the first hunk's section to where volamos
//!   loaded it. gdb moves only the first code hunk by `qOffsets`, so each
//!   other has a file of its own, which gdb is told to load as a library,
//!   at the address the hunk is at ([`build_all`]).
//! - `.debug_line`: DWARF 2 line numbers from the hunk's `LINE` blocks,
//!   one file entry per source name. Names are mapped to host paths by
//!   the caller, as the program's volumes and assigns would resolve them,
//!   since gdb has to open the source.
//! - `.debug_info` and `.debug_abbrev`: one compile unit that covers the
//!   code and points at the line table. That is all gdb needs to show
//!   `file:line`, set breakpoints by line and step by line.
//! - `.data` and `.bss`, with no contents: the first data and BSS hunks, at
//!   the addresses the linker's layout gives them (after the hunks before
//!   them), which gdb moves by the same `qOffsets` as the code. They hold
//!   the file-scope variables `SRC6` describes, so `print init` and
//!   `set var g = 42` work, `static`s included. A variable in any other
//!   data hunk is left out, as gdb relocates only the first of each kind.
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

use std::collections::{HashMap, HashSet};

use crate::linkmap::LinkMap;
use crate::loader::{HunkFile, HunkKind};
use crate::sasc::{self, Block, Encoding, Kind, Location, Module, Type, Var, base_type};

const SHT_PROGBITS: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_NOBITS: u32 = 8;
const SHF_ALLOC_WRITE: u32 = 0x3;
const SHF_ALLOC_EXEC: u32 = 0x6;
const STT_FUNC_GLOBAL: u8 = 0x12;
const EM_68K: u16 = 4;

/// Builds the ELF, or `None` when the first hunk is not code or has no
/// line information. `source_path` maps a source name as the debug hunk
/// records it (`WORK:src/x.c`) to the path gdb should open.
pub fn build(file: &HunkFile, source_path: &dyn Fn(&str) -> String) -> Option<Vec<u8>> {
    build_hunk(file, 0, source_path, true, None)
}

/// A file of debug information for gdb, and where it belongs.
pub struct SymbolFile {
    /// The path gdb is told to fetch it by.
    pub path: String,
    pub elf: Vec<u8>,
    /// The hunk of the program it describes.
    pub hunk: usize,
    /// Whether it is the program's own file (the first hunk's): gdb finds it
    /// by `qXfer:exec-file` and moves it by `qOffsets`. The others are loaded
    /// where their hunk is.
    pub is_program: bool,
}

/// The path of the first hunk's file, which `qXfer:exec-file` names: gdb
/// relocates it with `qOffsets`, as it does the program's own symbols.
pub const PROGRAM_PATH: &str = "/volamos/program.elf";

/// A file for each code hunk with line information: the first hunk's as
/// [`build`] makes it, and one for each of the others, `/volamos/hunkN.elf`,
/// at addresses of its own, which gdb is given as a library to load where the
/// hunk is (it moves only the first hunk of a kind by `qOffsets`). Only the
/// first has the variables. With the program's `link_map`, a module's variables
/// are placed from where the map says its data and BSS are, which no symbol of
/// the module's own is needed for.
pub fn build_all(
    file: &HunkFile,
    source_path: &dyn Fn(&str) -> String,
    link_map: Option<&LinkMap>,
) -> Vec<SymbolFile> {
    // Only the map of this very program: see `LinkMap::fits`.
    let link_map = link_map.filter(|m| m.fits(file));
    (0..file.hunks.len())
        .filter_map(|index| {
            let elf = build_hunk(file, index, source_path, index == 0, link_map)?;
            let path = if index == 0 {
                PROGRAM_PATH.to_string()
            } else {
                format!("/volamos/hunk{index}.elf")
            };
            Some(SymbolFile {
                path,
                elf,
                hunk: index,
                is_program: index == 0,
            })
        })
        .collect()
}

/// The ELF for the code hunk `index`. With `primary` it has the file-scope
/// variables, which are placed from the data and BSS hunks; the others do not.
fn build_hunk(
    file: &HunkFile,
    index: usize,
    source_path: &dyn Fn(&str) -> String,
    primary: bool,
    link_map: Option<&LinkMap>,
) -> Option<Vec<u8>> {
    let hunk = file.hunks.get(index).filter(|h| h.kind == HunkKind::Code)?;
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

    // The modules compiled with `DEBUG=SYMBOL` or more.
    let mut modules: Vec<Module> = hunk
        .debug_blocks
        .iter()
        .filter(|b| sasc::is_src6(b))
        .filter_map(|b| sasc::parse(b))
        .collect();
    // This hunk's modules come first: the functions are theirs, and refer to
    // them by index. The first hunk's file also has the file-scope variables
    // of the modules in the other code hunks, as where those are does not
    // depend on the hunk they are in.
    let own_modules = modules.len();
    if primary {
        for (i, other) in file.hunks.iter().enumerate() {
            if i != index && other.kind == HunkKind::Code {
                modules.extend(
                    other
                        .debug_blocks
                        .iter()
                        .filter(|b| sasc::is_src6(b))
                        .filter_map(|b| sasc::parse(b)),
                );
            }
        }
    }
    let mut funcs = functions(
        code_size,
        &modules[..own_modules],
        hunk.symbol_table().entries(),
    );
    for f in &mut funcs {
        if let Some((mi, fi)) = f.src6 {
            let function = &modules[mi].functions[fi];
            f.unwind_known =
                frame_instructions(&hunk.data, f.low, f.high, function.frame, &function.saved)
                    .is_some();
        }
    }

    let (globals, data_sections) = if primary {
        locate_globals(file, &modules, link_map)
    } else {
        (Vec::new(), Vec::new())
    };
    let abbrev = abbreviations();
    let line_offsets: Vec<(u32, u32)> = lines
        .iter()
        .map(|&(_, line, offset)| (line, offset))
        .collect();
    let info = debug_info(
        &comp_name,
        &comp_dir,
        code_size,
        &funcs,
        &globals,
        &modules,
        &line_offsets,
    );
    let line = line_program(&lines, code_size);
    let frame = debug_frame(&hunk.data, &funcs, &modules);
    let (symtab, strtab) = symbols(&funcs);
    Some(write_elf(&Parts {
        code: &hunk.data,
        abbrev: &abbrev,
        info: &info,
        line: &line,
        frame: &frame,
        symtab: &symtab,
        strtab: &strtab,
        data_sections: &data_sections,
    }))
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

/// A function of the program: its extent, and, if SAS/C's `SRC6` block named
/// it, where that block's parameters and locals are.
struct Func {
    name: String,
    low: u32,
    high: u32,
    /// `(module, function)` in the decoded `SRC6` modules.
    src6: Option<(usize, usize)>,
    /// Whether the call frame information could be worked out for it. If
    /// not, a variable on the stack has no place to be found from, and is
    /// left out.
    unwind_known: bool,
    /// Whether a symbol exports it: a `static` function has none.
    external: bool,
}

/// The functions of the code hunk: those `SRC6` names (statics too), and
/// the `HUNK_SYMBOL` symbols at other addresses. A function runs to the
/// next start, so labels at one address (aliases) all get the whole size.
fn functions(code_size: u32, modules: &[Module], table: &[(String, u32)]) -> Vec<Func> {
    let names: HashSet<&str> = table.iter().map(|(n, _)| n.as_str()).collect();
    let has = |name: &str| names.contains(name);
    // SAS/C puts `_` before every C name: drop it when the table has
    // `_main` and no `main`, unless that would collide with another symbol.
    let strip = has("_main") && !has("main");
    let shown = |name: &str| match name.strip_prefix('_') {
        Some(rest) if strip && !rest.is_empty() && !has(rest) => rest.to_string(),
        _ => name.to_string(),
    };

    let exported: HashSet<u32> = table.iter().map(|(_, v)| *v).collect();
    let mut symbols: Vec<(u32, &str)> = table
        .iter()
        .filter(|(_, v)| *v < code_size)
        .map(|(n, v)| (*v, n.as_str()))
        .collect();
    symbols.sort();
    let mut starts: Vec<u32> = symbols.iter().map(|&(v, _)| v).collect();
    for m in modules {
        starts.extend(m.functions.iter().map(|f| m.base.saturating_add(f.offset)));
    }
    starts.sort_unstable();
    starts.dedup();
    let next_start = |after: u32| {
        let at = starts.partition_point(|&s| s <= after);
        starts.get(at).copied().unwrap_or(code_size)
    };

    let mut out = Vec::new();
    for (mi, m) in modules.iter().enumerate() {
        for (fi, f) in m.functions.iter().enumerate() {
            let low = m.base.saturating_add(f.offset);
            if low >= code_size {
                continue;
            }
            let high = m
                .base
                .saturating_add(f.end)
                .min(next_start(low))
                .min(code_size)
                .max(low);
            out.push(Func {
                name: f.name.clone(),
                low,
                high,
                src6: Some((mi, fi)),
                unwind_known: true,
                external: exported.contains(&low),
            });
        }
    }
    let covered: HashSet<u32> = out.iter().map(|f| f.low).collect();
    for &(value, name) in &symbols {
        if !covered.contains(&value) {
            out.push(Func {
                name: shown(name),
                low: value,
                high: next_start(value),
                src6: None,
                unwind_known: true,
                external: true,
            });
        }
    }
    out.sort_by(|a, b| (a.low, &a.name).cmp(&(b.low, &b.name)));
    out
}

/// A file-scope variable, placed in the linked hunks.
struct Placed {
    module: usize,
    /// The function it is a `static` of, if it is: `(module, function)`.
    function: Option<(usize, usize)>,
    name: String,
    ty: Type,
    /// In the ELF's section for its hunk: the hunk's linked address plus
    /// the variable's offset in it.
    address: u32,
    external: bool,
}

/// A section of the ELF for a data or BSS hunk, with no contents.
struct DataSection {
    name: &'static str,
    address: u32,
    size: u32,
}

/// Where each module's file-scope variables are in the linked hunks.
///
/// `SRC6` gives a variable's offset in its module's data or BSS, which the
/// linker has placed somewhere in the executable: SAS/C's default puts both
/// in one data hunk, the BSS after the data. The base comes from the
/// `HUNK_SYMBOL` of any exported variable of the module (`_name`): the
/// symbol's value less the variable's offset. A `static` has no symbol, and
/// takes the base of its kind. A module with no exported variable of a kind,
/// or whose variables disagree about the base, has none of that kind placed.
///
/// The ELF has a section for the first data hunk and the first BSS hunk, at
/// their linked addresses (the sizes of the hunks before them): gdb moves
/// each kind by the `qOffsets` the gdbserver reports, which are for the first
/// hunk of each kind only.
fn locate_globals(
    file: &HunkFile,
    modules: &[Module],
    link_map: Option<&LinkMap>,
) -> (Vec<Placed>, Vec<DataSection>) {
    let mut linked_at = Vec::new();
    let mut at = 0u32;
    for h in &file.hunks {
        linked_at.push(at);
        at = at.saturating_add(h.reserved_size as u32);
    }
    let first = |kind| file.hunks.iter().position(|h| h.kind == kind);
    let (first_data, first_bss) = (first(HunkKind::Data), first(HunkKind::Bss));

    let mut symbol: HashMap<String, (usize, u32)> = HashMap::new();
    for (index, h) in file.hunks.iter().enumerate() {
        if h.kind != HunkKind::Code {
            for (name, value) in h.symbol_table().entries() {
                symbol.entry(name.clone()).or_insert((index, *value));
            }
        }
    }

    let mut placed = Vec::new();
    let mut used: Vec<usize> = Vec::new();
    for (mi, m) in modules.iter().enumerate() {
        let mut bases: HashMap<bool, HashSet<(usize, u32)>> = HashMap::new();
        for g in m.globals.iter().filter(|g| !g.is_static) {
            let found = symbol
                .get(&format!("_{}", g.name))
                .and_then(|&(index, value)| Some((index, value.checked_sub(g.offset)?)));
            if let Some(base) = found {
                bases.entry(g.bss).or_default().insert(base);
            }
        }
        // The link map says where the module's data and BSS are, whether or
        // not it exports a variable of the kind: the map's number is the
        // linker's own, so for a kind it gives, it is used in place of the
        // symbols'. A kind it doesn't give keeps the symbols'.
        if let Some(mapped) = link_map.and_then(|map| map.module_bases(m.base, m.code_size)) {
            for (bss, found) in [(false, mapped.data), (true, mapped.bss)] {
                if let Some(base) = found {
                    bases.insert(bss, HashSet::from([base]));
                }
            }
        }
        // The module's variables, then the `static`s of its functions: all
        // are offsets in the module's data or BSS.
        let statics = m
            .functions
            .iter()
            .enumerate()
            .flat_map(|(fi, f)| f.statics.iter().map(move |g| (Some((mi, fi)), g)));
        for (function, g) in m.globals.iter().map(|g| (None, g)).chain(statics) {
            let Some(found) = bases.get(&g.bss).filter(|b| b.len() == 1) else {
                continue;
            };
            let &(index, base) = found.iter().next().expect("one base");
            let in_hunk = base.saturating_add(g.offset);
            if Some(index) != first_data && Some(index) != first_bss
                || in_hunk as usize >= file.hunks[index].reserved_size
            {
                continue;
            }
            if !used.contains(&index) {
                used.push(index);
            }
            placed.push(Placed {
                module: mi,
                function,
                name: g.name.clone(),
                ty: g.ty.clone(),
                address: linked_at[index].saturating_add(in_hunk),
                external: !g.is_static,
            });
        }
    }
    used.sort_unstable();
    let sections = used
        .iter()
        .map(|&index| DataSection {
            name: if Some(index) == first_data {
                ".data"
            } else {
                ".bss"
            },
            address: linked_at[index],
            size: file.hunks[index].reserved_size as u32,
        })
        .collect();
    (placed, sections)
}

/// The symbol table and its strings.
fn symbols(funcs: &[Func]) -> (Vec<u8>, Vec<u8>) {
    let mut symtab = vec![0u8; 16];
    let mut strtab = vec![0u8];
    for f in funcs {
        symtab.extend((strtab.len() as u32).to_be_bytes());
        symtab.extend(f.low.to_be_bytes());
        symtab.extend(f.high.saturating_sub(f.low).to_be_bytes());
        symtab.extend([STT_FUNC_GLOBAL, 0, 0, 1]); // info, other, section 1 (.text)
        cstr(&f.name, &mut strtab);
    }
    (symtab, strtab)
}

// DWARF constants for the entries written below.
const DW_TAG_ARRAY_TYPE: u8 = 0x01;
const DW_TAG_ENUMERATION_TYPE: u8 = 0x04;
const DW_TAG_FORMAL_PARAMETER: u8 = 0x05;
const DW_TAG_LEXICAL_BLOCK: u8 = 0x0B;
const DW_TAG_MEMBER: u8 = 0x0D;
const DW_TAG_POINTER_TYPE: u8 = 0x0F;
const DW_TAG_COMPILE_UNIT: u8 = 0x11;
const DW_TAG_STRUCTURE_TYPE: u8 = 0x13;
const DW_TAG_SUBROUTINE_TYPE: u8 = 0x15;
const DW_TAG_UNION_TYPE: u8 = 0x17;
const DW_TAG_ENUMERATOR: u8 = 0x28;
const DW_TAG_SUBRANGE_TYPE: u8 = 0x21;
const DW_TAG_BASE_TYPE: u8 = 0x24;
const DW_TAG_TYPEDEF: u8 = 0x16;
const DW_TAG_SUBPROGRAM: u8 = 0x2E;
const DW_TAG_VARIABLE: u8 = 0x34;
const DW_AT_LOCATION: u8 = 0x02;
const DW_AT_NAME: u8 = 0x03;
const DW_AT_BIT_SIZE: u8 = 0x0D;
const DW_AT_CONST_VALUE: u8 = 0x1C;
const DW_AT_DATA_BIT_OFFSET: u8 = 0x6B;
const DW_AT_BYTE_SIZE: u8 = 0x0B;
const DW_AT_STMT_LIST: u8 = 0x10;
const DW_AT_LOW_PC: u8 = 0x11;
const DW_AT_HIGH_PC: u8 = 0x12;
const DW_AT_LANGUAGE: u8 = 0x13;
const DW_AT_COMP_DIR: u8 = 0x1B;
const DW_AT_PRODUCER: u8 = 0x25;
const DW_AT_UPPER_BOUND: u8 = 0x2F;
const DW_AT_ENCODING: u8 = 0x3E;
const DW_AT_EXTERNAL: u8 = 0x3F;
const DW_AT_FRAME_BASE: u8 = 0x40;
const DW_AT_TYPE: u8 = 0x49;
const DW_AT_DATA_MEMBER_LOCATION: u8 = 0x38;
const DW_AT_DECLARATION: u8 = 0x3C;
const DW_FORM_ADDR: u8 = 0x01;
const DW_FORM_BLOCK1: u8 = 0x0A;
const DW_FORM_DATA1: u8 = 0x0B;
const DW_FORM_SDATA: u8 = 0x0D;
const DW_FORM_DATA4: u8 = 0x06;
const DW_FORM_FLAG: u8 = 0x0C;
const DW_FORM_STRING: u8 = 0x08;
const DW_FORM_REF4: u8 = 0x13;
const DW_OP_ADDR: u8 = 0x03;
const DW_OP_PLUS_UCONST: u8 = 0x23;
const DW_OP_REG0: u8 = 0x50;
const DW_OP_FBREG: u8 = 0x91;
const DW_OP_CALL_FRAME_CFA: u8 = 0x9C;

// Abbreviation codes, in the order `abbreviations` writes them.
const AB_COMPILE_UNIT: u8 = 1;
const AB_SUBPROGRAM: u8 = 2;
const AB_SUBPROGRAM_VARS: u8 = 3;
const AB_VARIABLE: u8 = 4;
const AB_PARAMETER: u8 = 5;
const AB_BASE_TYPE: u8 = 6;
const AB_POINTER: u8 = 7;
const AB_STRUCT: u8 = 8;
const AB_MEMBER: u8 = 9;
const AB_TYPEDEF: u8 = 10;
const AB_ARRAY: u8 = 11;
const AB_SUBRANGE: u8 = 12;
const AB_SUBRANGE_OPEN: u8 = 13;
const AB_GLOBAL: u8 = 14;
const AB_GLOBAL_EXTERNAL: u8 = 15;
const AB_VOID_POINTER: u8 = 16;
const AB_FUNCTION: u8 = 17;
const AB_FUNCTION_VOID: u8 = 18;
const AB_TYPEDEF_VOID: u8 = 19;
const AB_UNION: u8 = 20;
const AB_ENUM: u8 = 21;
const AB_ENUMERATOR: u8 = 22;
const AB_MEMBER_BITS: u8 = 23;
const AB_BLOCK: u8 = 24;
/// A structure, a union and an enumeration declared and not defined.
const AB_STRUCT_DECLARATION: u8 = 25;
const AB_UNION_DECLARATION: u8 = 26;
const AB_ENUM_DECLARATION: u8 = 27;

/// `.debug_abbrev`: the shapes of the entries `debug_info` writes.
fn abbreviations() -> Vec<u8> {
    let mut out = Vec::new();
    let mut abbrev = |code: u8, tag: u8, children: bool, attrs: &[(u8, u8)]| {
        out.extend([code, tag, u8::from(children)]);
        for &(attr, form) in attrs {
            out.extend([attr, form]);
        }
        out.extend([0, 0]);
    };
    abbrev(
        AB_COMPILE_UNIT,
        DW_TAG_COMPILE_UNIT,
        true,
        &[
            (DW_AT_PRODUCER, DW_FORM_STRING),
            (DW_AT_LANGUAGE, DW_FORM_DATA1),
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_COMP_DIR, DW_FORM_STRING),
            (DW_AT_LOW_PC, DW_FORM_ADDR),
            (DW_AT_HIGH_PC, DW_FORM_ADDR),
            (DW_AT_STMT_LIST, DW_FORM_DATA4),
        ],
    );
    abbrev(
        AB_SUBPROGRAM,
        DW_TAG_SUBPROGRAM,
        false,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_LOW_PC, DW_FORM_ADDR),
            (DW_AT_HIGH_PC, DW_FORM_ADDR),
            (DW_AT_EXTERNAL, DW_FORM_FLAG),
        ],
    );
    abbrev(
        AB_SUBPROGRAM_VARS,
        DW_TAG_SUBPROGRAM,
        true,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_LOW_PC, DW_FORM_ADDR),
            (DW_AT_HIGH_PC, DW_FORM_ADDR),
            (DW_AT_FRAME_BASE, DW_FORM_BLOCK1),
            (DW_AT_EXTERNAL, DW_FORM_FLAG),
        ],
    );
    let variable = [
        (DW_AT_NAME, DW_FORM_STRING),
        (DW_AT_TYPE, DW_FORM_REF4),
        (DW_AT_LOCATION, DW_FORM_BLOCK1),
    ];
    abbrev(AB_VARIABLE, DW_TAG_VARIABLE, false, &variable);
    abbrev(AB_PARAMETER, DW_TAG_FORMAL_PARAMETER, false, &variable);
    abbrev(
        AB_BASE_TYPE,
        DW_TAG_BASE_TYPE,
        false,
        &[
            (DW_AT_BYTE_SIZE, DW_FORM_DATA1),
            (DW_AT_ENCODING, DW_FORM_DATA1),
            (DW_AT_NAME, DW_FORM_STRING),
        ],
    );
    abbrev(
        AB_POINTER,
        DW_TAG_POINTER_TYPE,
        false,
        &[(DW_AT_BYTE_SIZE, DW_FORM_DATA1), (DW_AT_TYPE, DW_FORM_REF4)],
    );
    abbrev(
        AB_STRUCT,
        DW_TAG_STRUCTURE_TYPE,
        true,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_BYTE_SIZE, DW_FORM_DATA4),
        ],
    );
    abbrev(
        AB_MEMBER,
        DW_TAG_MEMBER,
        false,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_TYPE, DW_FORM_REF4),
            (DW_AT_DATA_MEMBER_LOCATION, DW_FORM_BLOCK1),
        ],
    );
    abbrev(
        AB_TYPEDEF,
        DW_TAG_TYPEDEF,
        false,
        &[(DW_AT_NAME, DW_FORM_STRING), (DW_AT_TYPE, DW_FORM_REF4)],
    );
    abbrev(
        AB_ARRAY,
        DW_TAG_ARRAY_TYPE,
        true,
        &[(DW_AT_TYPE, DW_FORM_REF4)],
    );
    abbrev(
        AB_SUBRANGE,
        DW_TAG_SUBRANGE_TYPE,
        false,
        &[(DW_AT_UPPER_BOUND, DW_FORM_DATA4)],
    );
    abbrev(AB_SUBRANGE_OPEN, DW_TAG_SUBRANGE_TYPE, false, &[]);
    abbrev(AB_GLOBAL, DW_TAG_VARIABLE, false, &variable);
    abbrev(
        AB_GLOBAL_EXTERNAL,
        DW_TAG_VARIABLE,
        false,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_TYPE, DW_FORM_REF4),
            (DW_AT_LOCATION, DW_FORM_BLOCK1),
            (DW_AT_EXTERNAL, DW_FORM_FLAG),
        ],
    );
    abbrev(
        AB_BLOCK,
        DW_TAG_LEXICAL_BLOCK,
        true,
        &[(DW_AT_LOW_PC, DW_FORM_ADDR), (DW_AT_HIGH_PC, DW_FORM_ADDR)],
    );
    abbrev(
        AB_VOID_POINTER,
        DW_TAG_POINTER_TYPE,
        false,
        &[(DW_AT_BYTE_SIZE, DW_FORM_DATA1)],
    );
    abbrev(
        AB_FUNCTION,
        DW_TAG_SUBROUTINE_TYPE,
        false,
        &[(DW_AT_TYPE, DW_FORM_REF4)],
    );
    abbrev(AB_FUNCTION_VOID, DW_TAG_SUBROUTINE_TYPE, false, &[]);
    abbrev(
        AB_TYPEDEF_VOID,
        DW_TAG_TYPEDEF,
        false,
        &[(DW_AT_NAME, DW_FORM_STRING)],
    );
    abbrev(
        AB_UNION,
        DW_TAG_UNION_TYPE,
        true,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_BYTE_SIZE, DW_FORM_DATA4),
        ],
    );
    abbrev(
        AB_ENUM,
        DW_TAG_ENUMERATION_TYPE,
        true,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_BYTE_SIZE, DW_FORM_DATA4),
        ],
    );
    abbrev(
        AB_ENUMERATOR,
        DW_TAG_ENUMERATOR,
        false,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_CONST_VALUE, DW_FORM_SDATA),
        ],
    );
    // A bit-field: its place is a bit offset from the start of the
    // structure (DWARF 4's `DW_AT_data_bit_offset`) and a width.
    abbrev(
        AB_MEMBER_BITS,
        DW_TAG_MEMBER,
        false,
        &[
            (DW_AT_NAME, DW_FORM_STRING),
            (DW_AT_TYPE, DW_FORM_REF4),
            (DW_AT_BIT_SIZE, DW_FORM_DATA1),
            (DW_AT_DATA_BIT_OFFSET, DW_FORM_DATA4),
        ],
    );
    for (code, tag) in [
        (AB_STRUCT_DECLARATION, DW_TAG_STRUCTURE_TYPE),
        (AB_UNION_DECLARATION, DW_TAG_UNION_TYPE),
        (AB_ENUM_DECLARATION, DW_TAG_ENUMERATION_TYPE),
    ] {
        abbrev(
            code,
            tag,
            false,
            &[
                (DW_AT_NAME, DW_FORM_STRING),
                (DW_AT_DECLARATION, DW_FORM_FLAG),
            ],
        );
    }
    out.push(0);
    out
}

/// A type of one module, as the DIE for it is looked up.
type TypeKey = (usize, Type);

/// Writes the DIEs of types, each once, dependencies first. A cycle (a
/// structure with a pointer to itself) refers forward to a DIE not yet
/// written: those references are patched at the end.
struct TypeDies<'a> {
    modules: &'a [Module],
    /// The compile unit's DIEs; offsets into the unit count its 11-byte header.
    dies: Vec<u8>,
    at: HashMap<TypeKey, u32>,
    fixups: Vec<(usize, TypeKey)>,
    building: HashSet<TypeKey>,
    /// Whether a bit-field was written: it needs DWARF 4.
    bit_fields: bool,
}

/// The size of a unit header, which DIE offsets count from.
const UNIT_HEADER: u32 = 11;

impl TypeDies<'_> {
    /// The types `ty`'s DIE refers to, in the order it refers to them.
    fn dependencies(&self, module: usize, ty: &Type) -> Vec<Type> {
        let types = &self.modules[module].types;
        match ty {
            Type::Pointer(inner) | Type::Array(inner, _) | Type::Function(inner) => {
                vec![(**inner).clone()]
            }
            Type::Typedef(o) => vec![types.typedef(*o).expect("a checked typedef").1.clone()],
            Type::Tagged(o) => types
                .tagged(*o)
                .expect("a checked structure")
                .members
                .iter()
                .map(|m| m.ty.clone())
                .collect(),
            Type::Base(_) | Type::Void => Vec::new(),
        }
    }

    /// The reference to `dep`'s DIE, to be written at `position` of the
    /// unit's DIEs, or a placeholder if it is not written yet.
    fn reference(&mut self, dep: &TypeKey, position: usize) -> [u8; 4] {
        match self.at.get(dep) {
            Some(offset) => offset.to_be_bytes(),
            None => {
                self.fixups.push((position, dep.clone()));
                [0; 4]
            }
        }
    }

    fn build(&mut self, module: usize, ty: &Type) -> TypeKey {
        let key = (module, ty.clone());
        if self.at.contains_key(&key) || self.building.contains(&key) {
            return key;
        }
        self.building.insert(key.clone());
        // `void` has no DIE: a reference to it is an attribute left out.
        let deps: Vec<Option<TypeKey>> = self
            .dependencies(module, ty)
            .iter()
            .map(|d| (*d != Type::Void).then(|| self.build(module, d)))
            .collect();
        self.building.remove(&key);

        let here = self.dies.len();
        let mut body: Vec<u8> = Vec::new();
        match ty {
            Type::Pointer(_) => match &deps[0] {
                Some(dep) => {
                    body.extend([AB_POINTER, 4]);
                    let r = self.reference(dep, here + body.len());
                    body.extend(r);
                }
                None => body.extend([AB_VOID_POINTER, 4]),
            },
            Type::Function(_) => match &deps[0] {
                Some(dep) => {
                    body.push(AB_FUNCTION);
                    let r = self.reference(dep, here + body.len());
                    body.extend(r);
                }
                None => body.push(AB_FUNCTION_VOID),
            },
            Type::Typedef(o) => {
                let name = self.modules[module]
                    .types
                    .typedef(*o)
                    .expect("checked")
                    .0
                    .to_string();
                match &deps[0] {
                    Some(dep) => {
                        body.push(AB_TYPEDEF);
                        cstr(&name, &mut body);
                        let r = self.reference(dep, here + body.len());
                        body.extend(r);
                    }
                    None => {
                        body.push(AB_TYPEDEF_VOID);
                        cstr(&name, &mut body);
                    }
                }
            }
            Type::Tagged(o) => {
                let t = self.modules[module]
                    .types
                    .tagged(*o)
                    .expect("checked")
                    .clone();
                if t.incomplete {
                    // gdb says "incomplete type" for one, and not that it has
                    // no fields.
                    body.push(match t.kind {
                        Kind::Struct => AB_STRUCT_DECLARATION,
                        Kind::Union => AB_UNION_DECLARATION,
                        Kind::Enum => AB_ENUM_DECLARATION,
                    });
                    cstr(&t.name, &mut body);
                    body.push(1);
                    self.at.insert(key.clone(), UNIT_HEADER + here as u32);
                    self.dies.extend(body);
                    return key;
                }
                body.push(match t.kind {
                    Kind::Struct => AB_STRUCT,
                    Kind::Union => AB_UNION,
                    Kind::Enum => AB_ENUM,
                });
                cstr(&t.name, &mut body);
                body.extend(t.size.to_be_bytes());
                for (name, value) in &t.enumerators {
                    body.push(AB_ENUMERATOR);
                    cstr(name, &mut body);
                    sleb(*value, &mut body);
                }
                for (member, dep) in t.members.iter().zip(&deps) {
                    let dep = dep.as_ref().expect("a member has a type");
                    match member.bits {
                        Some(bits) => {
                            self.bit_fields = true;
                            body.push(AB_MEMBER_BITS);
                            cstr(&member.name, &mut body);
                            let r = self.reference(dep, here + body.len());
                            body.extend(r);
                            body.push(bits.size as u8);
                            let from_start =
                                member.offset.saturating_mul(8).saturating_add(bits.offset);
                            body.extend(from_start.to_be_bytes());
                        }
                        None => {
                            body.push(AB_MEMBER);
                            cstr(&member.name, &mut body);
                            let r = self.reference(dep, here + body.len());
                            body.extend(r);
                            let mut location = vec![DW_OP_PLUS_UCONST];
                            uleb(member.offset, &mut location);
                            body.push(location.len() as u8);
                            body.extend(location);
                        }
                    }
                }
                body.push(0);
            }
            Type::Array(_, length) => {
                body.push(AB_ARRAY);
                let dep = deps[0].as_ref().expect("an array has an element type");
                let r = self.reference(dep, here + body.len());
                body.extend(r);
                match length {
                    Some(n) if *n > 0 => {
                        body.push(AB_SUBRANGE);
                        body.extend((n - 1).to_be_bytes());
                    }
                    _ => body.push(AB_SUBRANGE_OPEN),
                }
                body.push(0);
            }
            Type::Base(code) => {
                let (name, size, encoding) = base_type(*code).expect("a decoded base type");
                let dwarf = match encoding {
                    Encoding::Float => 4,
                    Encoding::Signed => 5,
                    Encoding::SignedChar => 6,
                    Encoding::Unsigned => 7,
                    Encoding::UnsignedChar => 8,
                };
                body.extend([AB_BASE_TYPE, size, dwarf]);
                cstr(name, &mut body);
            }
            Type::Void => unreachable!("void has no DIE: a reference to it is left out"),
        }
        self.at.insert(key.clone(), UNIT_HEADER + here as u32);
        self.dies.extend(body);
        key
    }

    /// The offset of `ty`'s DIE, written if need be.
    fn type_ref(&mut self, module: usize, ty: &Type) -> u32 {
        let key = self.build(module, ty);
        self.at[&key]
    }

    fn finish(mut self) -> Vec<u8> {
        for (position, key) in std::mem::take(&mut self.fixups) {
            let offset = self.at[&key];
            self.dies[position..position + 4].copy_from_slice(&offset.to_be_bytes());
        }
        self.dies
    }
}

/// The DWARF location of a variable: its register, or an offset from the
/// frame base, which is the CFA. SAS/C's offsets count from the stack
/// pointer on entry, where the return address is, and the CFA is 4 above.
fn location(var: &Var) -> Vec<u8> {
    match var.location {
        Location::Register(r) => vec![DW_OP_REG0 + r],
        Location::Stack(offset) => {
            let mut out = vec![DW_OP_FBREG];
            sleb(offset.saturating_sub(4), &mut out);
            out
        }
    }
}

/// A block of a function, ready to be written: its range of code, its
/// variables with their type DIEs, and the blocks inside it.
struct PlannedBlock<'a> {
    low: u32,
    high: u32,
    vars: Vec<(&'a Var, u32)>,
    blocks: Vec<PlannedBlock<'a>>,
}

/// The range of code of a block that covers lines `first` to `last`, within
/// the function `low..high`: from the first instruction with one of those
/// lines to the next instruction with a line that is not. `lines` are
/// `(line, offset)` for the whole code hunk. `None` if there is no code with
/// one of them.
fn block_range(
    lines: &[(u32, u32)],
    low: u32,
    high: u32,
    first: u32,
    last: u32,
) -> Option<(u32, u32)> {
    let mut inside = lines
        .iter()
        .filter(|&&(line, offset)| (first..=last).contains(&line) && (low..high).contains(&offset))
        .map(|&(_, offset)| offset);
    let start = inside.next()?;
    let (start, end) = inside.fold((start, start), |(lo, hi), o| (lo.min(o), hi.max(o)));
    let after = lines
        .iter()
        .map(|&(_, offset)| offset)
        .filter(|&o| o > end && o < high)
        .min()
        .unwrap_or(high);
    (start < after).then_some((start, after))
}

/// The blocks of function `f` that have code, with their types written. A
/// block without code has its blocks taken up a level instead.
fn plan_blocks<'a>(
    blocks: &'a [Block],
    module: usize,
    f: &Func,
    lines: &[(u32, u32)],
    types: &mut TypeDies,
) -> Vec<PlannedBlock<'a>> {
    let mut out = Vec::new();
    for b in blocks {
        let inner = plan_blocks(&b.blocks, module, f, lines, types);
        let Some((low, high)) = block_range(lines, f.low, f.high, b.first_line, b.last_line) else {
            out.extend(inner);
            continue;
        };
        let vars = b
            .autos
            .iter()
            // Without a frame table a stack variable has no place.
            .filter(|v| f.unwind_known || matches!(v.location, Location::Register(_)))
            .map(|v| (v, types.type_ref(module, &v.ty)))
            .collect();
        out.push(PlannedBlock {
            low,
            high,
            vars,
            blocks: inner,
        });
    }
    out
}

fn write_block(out: &mut Vec<u8>, b: &PlannedBlock) {
    out.push(AB_BLOCK);
    out.extend(b.low.to_be_bytes());
    out.extend(b.high.to_be_bytes());
    for (v, type_ref) in &b.vars {
        let expr = location(v);
        out.push(AB_VARIABLE);
        cstr(&v.name, out);
        out.extend(type_ref.to_be_bytes());
        out.push(expr.len() as u8);
        out.extend(expr);
    }
    for inner in &b.blocks {
        write_block(out, inner);
    }
    out.push(0);
}

/// The DIE of a variable at an address: a file-scope one, or a `static`
/// in a function (which is not external).
fn write_global(out: &mut Vec<u8>, g: &Placed, type_ref: u32) {
    out.push(if g.external {
        AB_GLOBAL_EXTERNAL
    } else {
        AB_GLOBAL
    });
    cstr(&g.name, out);
    out.extend(type_ref.to_be_bytes());
    out.push(5);
    out.push(DW_OP_ADDR);
    out.extend(g.address.to_be_bytes());
    if g.external {
        out.push(1);
    }
}

/// `.debug_info` (DWARF 2): one compile unit with a subprogram per function,
/// and for those that `SRC6` described, their parameters and locals with
/// their types. The compile unit has the name, the directory it was built
/// in, the code's address range, and the line table at offset 0 of
/// `.debug_line`.
fn debug_info(
    name: &str,
    comp_dir: &str,
    code_size: u32,
    funcs: &[Func],
    globals: &[Placed],
    modules: &[Module],
    lines: &[(u32, u32)],
) -> Vec<u8> {
    let mut unit = vec![AB_COMPILE_UNIT];
    cstr("volamos", &mut unit);
    unit.push(1); // DW_LANG_C89
    cstr(name, &mut unit);
    cstr(comp_dir, &mut unit);
    unit.extend(0u32.to_be_bytes());
    unit.extend(code_size.to_be_bytes());
    unit.extend(0u32.to_be_bytes()); // stmt_list
    let mut types = TypeDies {
        modules,
        dies: unit,
        at: HashMap::new(),
        fixups: Vec::new(),
        building: HashSet::new(),
        bit_fields: false,
    };

    for g in globals.iter().filter(|g| g.function.is_none()) {
        let r = types.type_ref(g.module, &g.ty);
        write_global(&mut types.dies, g, r);
    }
    for f in funcs {
        let vars: Vec<(u8, &Var, usize)> = match f.src6 {
            Some((mi, fi)) => {
                let function = &modules[mi].functions[fi];
                function
                    .params
                    .iter()
                    .map(|v| (AB_PARAMETER, v, mi))
                    .chain(function.autos.iter().map(|v| (AB_VARIABLE, v, mi)))
                    // Without a frame table a stack variable has no place.
                    .filter(|(_, v, _)| {
                        f.unwind_known || matches!(v.location, Location::Register(_))
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        let statics: Vec<&Placed> = match f.src6 {
            Some(key) => globals.iter().filter(|g| g.function == Some(key)).collect(),
            None => Vec::new(),
        };
        // The blocks that have a range of code, with their variables.
        let blocks = match f.src6 {
            Some((mi, fi)) => {
                plan_blocks(&modules[mi].functions[fi].blocks, mi, f, lines, &mut types)
            }
            None => Vec::new(),
        };
        if vars.is_empty() && statics.is_empty() && blocks.is_empty() {
            let entry = &mut types.dies;
            entry.push(AB_SUBPROGRAM);
            cstr(&f.name, entry);
            entry.extend(f.low.to_be_bytes());
            entry.extend(f.high.to_be_bytes());
            entry.push(u8::from(f.external));
            continue;
        }
        // The types first: their DIEs can't nest in the subprogram's.
        let refs: Vec<u32> = vars
            .iter()
            .map(|(_, v, mi)| types.type_ref(*mi, &v.ty))
            .collect();
        let static_refs: Vec<u32> = statics
            .iter()
            .map(|g| types.type_ref(g.module, &g.ty))
            .collect();
        let entry = &mut types.dies;
        entry.push(AB_SUBPROGRAM_VARS);
        cstr(&f.name, entry);
        entry.extend(f.low.to_be_bytes());
        entry.extend(f.high.to_be_bytes());
        entry.extend([1, DW_OP_CALL_FRAME_CFA, u8::from(f.external)]);
        for ((code, v, _), r) in vars.iter().zip(&refs) {
            let expr = location(v);
            entry.push(*code);
            cstr(&v.name, entry);
            entry.extend(r.to_be_bytes());
            entry.push(expr.len() as u8);
            entry.extend(expr);
        }
        for (g, r) in statics.iter().zip(&static_refs) {
            write_global(entry, g, *r);
        }
        for block in &blocks {
            write_block(entry, block);
        }
        entry.push(0);
    }
    types.dies.push(0);
    // Version 4 if there is a bit-field, for its `DW_AT_data_bit_offset`:
    // the layout of the unit's header is the same as version 2's, which a
    // gdb that is older reads.
    let version: u16 = if types.bit_fields { 4 } else { 2 };
    let dies = types.finish();

    let mut body = version.to_be_bytes().to_vec();
    body.extend(0u32.to_be_bytes()); // abbrev offset
    body.push(4); // address size
    body.extend(dies);
    let mut info = (body.len() as u32).to_be_bytes().to_vec();
    info.extend(body);
    info
}

// --- Call frame information ---
//
// SAS/C code has no frame pointer, so gdb cannot unwind it from the
// registers alone. `.debug_frame` says where the return address is for each
// function that `SRC6` described, from its frame size and saved registers
// and a look at the prologue and the code around calls.

/// DWARF register numbers for the m68k: D0-D7 are 0-7, A0-A7 8-15, and the
/// return address column (the PC) 24. A7 is the stack pointer.
const SP: u8 = 15;
const RA: u8 = 24;
/// How far into a function to look for its stack adjustments.
const PROLOGUE_BYTES: u32 = 48;
/// How far after a call to look for the code that pops its arguments.
const CLEANUP_WINDOW: usize = 16;

fn word(code: &[u8], at: usize) -> Option<u16> {
    let s = code.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

fn long(code: &[u8], at: usize) -> Option<u32> {
    let s = code.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// `(bytes, length)` if the word at `at` starts an instruction SAS/C uses in
/// a prologue to make room on the stack (`subq #n,sp`, `suba #n,sp`,
/// `lea -n(sp),sp`) or to save registers (`movem.l regs,-(sp)`,
/// `move.l reg,-(sp)`, `fmovem.x regs,-(sp)`): the number of bytes it
/// pushes and its length.
fn stack_change(code: &[u8], at: usize) -> Option<(u32, usize)> {
    let w = word(code, at)?;
    match w {
        0x48E7 => Some((4 * word(code, at + 2)?.count_ones(), 4)), // movem.l regs,-(sp)
        0x9EFC => word(code, at + 2)
            .filter(|&n| n < 0x8000)
            .map(|n| (u32::from(n), 4)), // suba.w #n,sp
        // fmovem.x list,-(sp): 12 bytes for each FP register saved.
        0xF227 => {
            let list = word(code, at + 2)?;
            (list & 0xFF00 == 0xE000).then(|| (12 * (list & 0xFF).count_ones(), 4))
        }
        0x9FFC => Some((long(code, at + 2)?, 6)), // suba.l #n,sp
        0x4FEF => {
            let disp = word(code, at + 2)? as i16; // lea -n(sp),sp
            (disp < 0).then(|| (u32::from(disp.unsigned_abs()), 4))
        }
        _ if w & 0xFFF0 == 0x2F00 => Some((4, 2)), // move.l Dn/An,-(sp)
        _ if matches!(w & 0xF1FF, 0x514F | 0x518F) => {
            let n = u32::from((w >> 9) & 7); // subq #n,sp
            Some((if n == 0 { 8 } else { n }, 2))
        }
        _ => None,
    }
}

/// The address after the stack adjustments of a function's prologue, found
/// by adding them up until they come to `frame` (the bytes of stack the
/// function uses below its return address, from `SRC6`): scanning on past
/// that would take an argument push in the body for a register save. `None`
/// if they don't add up.
fn prologue_end(code: &[u8], low: u32, high: u32, frame: u32) -> Option<u32> {
    let end = high.min(low + PROLOGUE_BYTES) as usize;
    let (mut at, mut total) = (low as usize, 0u32);
    while at + 2 <= end.min(code.len()) {
        let Some((bytes, length)) = stack_change(code, at) else {
            at += 2;
            continue;
        };
        total += bytes;
        at += length;
        if total == frame {
            return Some(at as u32);
        }
        if total > frame {
            return None;
        }
    }
    None
}

/// The address after the call instruction at `at`, or `None` if it isn't
/// one: `bsr.s`/`.w`, `jsr abs.l`, `jsr d16(An)` or `d16(pc)`.
fn call_end(code: &[u8], at: usize) -> Option<usize> {
    let w = word(code, at)?;
    if w & 0xFF00 == 0x6100 {
        // `bsr.s` has its displacement in the opcode, `.w` a word after it,
        // and a 68020's `.l` (0xFF in the opcode) a longword.
        return Some(
            at + match w & 0xFF {
                0 => 4,
                0xFF => 6,
                _ => 2,
            },
        );
    }
    if w == 0x4EB9 {
        return Some(at + 6);
    }
    (w & 0xFFF8 == 0x4EA8 || w == 0x4EBA).then_some(at + 4)
}

/// `(bytes, length)` if the instruction at `at` pops bytes from the stack
/// after a call (`addq #n,sp`, `lea n(sp),sp`, `adda #n,sp`), else `(0, 0)`.
fn cleanup(code: &[u8], at: usize) -> (u32, usize) {
    let Some(w) = word(code, at) else {
        return (0, 0);
    };
    if matches!(w & 0xF1FF, 0x504F | 0x508F) {
        let n = u32::from((w >> 9) & 7);
        return (if n == 0 { 8 } else { n }, 2);
    }
    // `lea` and `adda.w` sign-extend: 0x8000 and up is a negative one, a push.
    match (word(code, at + 2), long(code, at + 2)) {
        (Some(arg), _) if matches!(w, 0x4FEF | 0xDEFC) && arg < 0x8000 => (u32::from(arg), 4),
        (_, Some(arg)) if w == 0xDFFC && arg < 0x8000_0000 => (arg, 6), // adda.l #n,sp
        _ => (0, 0),
    }
}

/// `DW_CFA_advance_loc` for `delta` bytes (the code alignment is 2).
fn advance(delta: u32, out: &mut Vec<u8>) {
    let mut units = delta / 2;
    while units > 0 {
        let step = units.min(0xFFFF);
        match step {
            1..=0x3F => out.push(0x40 | step as u8),
            0x40..=0xFF => out.extend([0x02, step as u8]),
            _ => {
                out.push(0x03);
                out.extend((step as u16).to_be_bytes());
            }
        }
        units -= step;
    }
}

/// CFI for a function: the CFA is `sp+4` on entry; once the prologue has
/// made its room and saved its registers it is `sp+4+frame`, with the
/// registers at the bottom of the frame. SAS/C callers push arguments and
/// pop them after the call, so around each call the stack pointer is lower
/// than the frame says.
fn frame_instructions(
    code: &[u8],
    low: u32,
    high: u32,
    frame: u16,
    saved: &[u8],
) -> Option<Vec<u8>> {
    let end = if frame != 0 {
        prologue_end(code, low, high, u32::from(frame))
    } else {
        None
    };
    if frame != 0 && end.is_none() {
        return None; // not the shape this knows: no table, rather than a wrong one
    }
    let mut out = Vec::new();
    let (mut at, mut base) = (low, 4u32);
    if let Some(end) = end {
        let total = 4 + u32::from(frame);
        advance(end - at, &mut out);
        out.push(0x0E); // DW_CFA_def_cfa_offset
        uleb(total, &mut out);
        for (index, reg) in saved.iter().enumerate() {
            out.push(0x80 | reg); // DW_CFA_offset: lowest register at the lowest address
            uleb(total.saturating_sub(4 * index as u32) / 4, &mut out);
        }
        at = end;
        base = total;
    }
    let mut cursor = at as usize;
    let limit = (high as usize).min(code.len());
    let mut at = at as usize;
    while cursor + 2 <= limit {
        let Some(stop) = call_end(code, cursor) else {
            cursor += 2;
            continue;
        };
        // SAS/C pops a call's arguments itself, not always at once: look
        // for the `addq #n,sp` (or the like) in the next few instructions,
        // giving up at another call, which would make the amount ambiguous.
        let (mut popped, mut after) = (0, 0);
        let mut probe = stop;
        while probe + 2 <= limit.min(stop + CLEANUP_WINDOW) {
            if call_end(code, probe).is_some() {
                break;
            }
            let (bytes, length) = cleanup(code, probe);
            if bytes != 0 {
                (popped, after) = (bytes, probe + length);
                break;
            }
            probe += 2;
        }
        if popped == 0 {
            cursor = stop;
            continue;
        }
        advance((cursor - at) as u32, &mut out);
        out.push(0x0E);
        uleb(base + popped, &mut out); // arguments pushed
        advance((after - cursor) as u32, &mut out);
        out.push(0x0E);
        uleb(base, &mut out); // popped again
        at = after;
        cursor = after;
    }
    Some(out)
}

/// `.debug_frame` (DWARF 2): one CIE and an FDE per function that `SRC6`
/// described, so gdb can unwind through them without a frame pointer.
fn debug_frame(code: &[u8], funcs: &[Func], modules: &[Module]) -> Vec<u8> {
    fn pad(mut blob: Vec<u8>) -> Vec<u8> {
        while !blob.len().is_multiple_of(4) {
            blob.push(0);
        }
        blob
    }
    let mut cie = 0xFFFF_FFFFu32.to_be_bytes().to_vec(); // the CIE id
    cie.extend([1, 0]); // version, no augmentation
    uleb(2, &mut cie); // code alignment
    sleb(-4, &mut cie); // data alignment
    cie.push(RA);
    cie.push(0x0C); // DW_CFA_def_cfa: sp + 4
    uleb(u32::from(SP), &mut cie);
    uleb(4, &mut cie);
    cie.push(0x80 | RA); // DW_CFA_offset: the return address at cfa-4
    uleb(1, &mut cie);
    let cie = pad(cie);
    let mut out = (cie.len() as u32).to_be_bytes().to_vec();
    out.extend(cie);
    if funcs.iter().all(|f| f.src6.is_none()) {
        return Vec::new();
    }
    for f in funcs {
        let Some((mi, fi)) = f.src6 else { continue };
        let function = &modules[mi].functions[fi];
        let mut fde = 0u32.to_be_bytes().to_vec(); // the CIE, at offset 0
        fde.extend(f.low.to_be_bytes());
        fde.extend(f.high.saturating_sub(f.low).to_be_bytes());
        let Some(rows) = frame_instructions(code, f.low, f.high, function.frame, &function.saved)
        else {
            continue; // no FDE: the default row would say a wrong CFA everywhere
        };
        fde.extend(rows);
        let fde = pad(fde);
        out.extend((fde.len() as u32).to_be_bytes());
        out.extend(fde);
    }
    out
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

/// What goes into the ELF.
struct Parts<'a> {
    code: &'a [u8],
    abbrev: &'a [u8],
    info: &'a [u8],
    line: &'a [u8],
    frame: &'a [u8],
    symtab: &'a [u8],
    strtab: &'a [u8],
    data_sections: &'a [DataSection],
}

fn write_elf(parts: &Parts) -> Vec<u8> {
    let Parts {
        code,
        abbrev,
        info,
        line,
        frame,
        symtab,
        strtab,
        data_sections,
    } = *parts;
    let plain = |name, content| Section {
        name,
        kind: SHT_PROGBITS,
        flags: 0,
        content,
        link: 0,
        info: 0,
        entsize: 0,
    };
    let mut sections = vec![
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
    if !frame.is_empty() {
        sections.push(plain(".debug_frame", frame));
    }
    let mut names = vec![0u8];
    let mut name_at = Vec::new();
    for section in &sections {
        name_at.push(names.len() as u32);
        cstr(section.name, &mut names);
    }
    for section in data_sections {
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
    // Data sections have no contents: SHT_NOBITS, ALLOC | WRITE.
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    for (section, &name) in data_sections.iter().zip(&name_at[sections.len()..]) {
        headers.push([
            name,
            SHT_NOBITS,
            SHF_ALLOC_WRITE,
            section.address,
            out.len() as u32,
            section.size,
            0,
            0,
            4,
            0,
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
    use crate::sasc;
    use std::collections::HashMap;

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

    /// A section of an ELF built here: name, type, flags and content.
    type ElfSection = (String, u32, u32, Vec<u8>);

    /// The sections of an ELF built here, by name.
    fn sections(elf: &[u8]) -> Vec<ElfSection> {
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

    // --- Variables, types and frame information from SRC6 ---

    use crate::sasc_testdata as src6;

    /// A DIE read back from `.debug_info`: its tag, its attributes by
    /// code, its offset in the unit, and its children.
    #[derive(Debug)]
    struct Die {
        offset: u32,
        tag: u8,
        attrs: Vec<(u8, Value)>,
        children: Vec<Die>,
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Value {
        Str(String),
        Num(u32),
        Block(Vec<u8>),
    }

    impl Die {
        fn attr(&self, code: u8) -> Option<&Value> {
            self.attrs.iter().find(|(c, _)| *c == code).map(|(_, v)| v)
        }
        fn name(&self) -> String {
            match self.attr(DW_AT_NAME) {
                Some(Value::Str(s)) => s.clone(),
                _ => String::new(),
            }
        }
        fn num(&self, code: u8) -> u32 {
            match self.attr(code) {
                Some(Value::Num(n)) => *n,
                other => panic!("no number for {code:#x}: {other:?}"),
            }
        }
        fn block(&self, code: u8) -> Vec<u8> {
            match self.attr(code) {
                Some(Value::Block(b)) => b.clone(),
                other => panic!("no block for {code:#x}: {other:?}"),
            }
        }
    }

    fn read_uleb(b: &[u8], at: &mut usize) -> u32 {
        let (mut v, mut shift) = (0u32, 0);
        loop {
            let byte = b[*at];
            *at += 1;
            v |= u32::from(byte & 0x7F) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return v;
            }
        }
    }

    /// The DIE tree of the one compile unit in `.debug_info`, read with the
    /// abbreviations in `.debug_abbrev`: a reader that shares nothing with
    /// the writer but the format.
    fn parse_dies(abbrev: &[u8], info: &[u8]) -> Die {
        let mut table = HashMap::new(); // code -> (tag, children, [(attr, form)])
        let mut at = 0;
        while abbrev[at] != 0 {
            let code = read_uleb(abbrev, &mut at);
            let tag = read_uleb(abbrev, &mut at) as u8;
            let children = abbrev[at] != 0;
            at += 1;
            let mut attrs = Vec::new();
            while abbrev[at] != 0 || abbrev[at + 1] != 0 {
                attrs.push((
                    read_uleb(abbrev, &mut at) as u8,
                    read_uleb(abbrev, &mut at) as u8,
                ));
            }
            at += 2;
            table.insert(code, (tag, children, attrs));
        }
        let unit_end = 4 + u32::from_be_bytes(info[..4].try_into().unwrap()) as usize;
        assert_eq!(unit_end, info.len(), "the unit's length");
        assert!(matches!(info[5], 2 | 4), "DWARF 2, or 4 with a bit-field");
        assert_eq!(info[10], 4, "4-byte addresses");
        let mut at = 11;
        let mut stack: Vec<Die> = Vec::new();
        let mut root = None;
        while at < unit_end {
            let offset = at as u32;
            let code = read_uleb(info, &mut at);
            if code == 0 {
                let done = stack.pop().expect("a terminator closes a DIE");
                match stack.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None => root = Some(done),
                }
                continue;
            }
            let (tag, children, attrs) = &table[&code];
            let mut die = Die {
                offset,
                tag: *tag,
                attrs: Vec::new(),
                children: Vec::new(),
            };
            for &(attr, form) in attrs {
                let value = match form {
                    DW_FORM_STRING => {
                        let end = at + info[at..].iter().position(|&b| b == 0).unwrap();
                        let s = String::from_utf8(info[at..end].to_vec()).unwrap();
                        at = end + 1;
                        Value::Str(s)
                    }
                    DW_FORM_DATA1 | DW_FORM_FLAG => {
                        at += 1;
                        Value::Num(u32::from(info[at - 1]))
                    }
                    DW_FORM_SDATA => {
                        // A signed LEB128, kept as the `u32` it sign-extends to.
                        let (mut v, mut shift) = (0i64, 0);
                        loop {
                            let byte = info[at];
                            at += 1;
                            v |= i64::from(byte & 0x7F) << shift;
                            shift += 7;
                            if byte & 0x80 == 0 {
                                if byte & 0x40 != 0 {
                                    v |= -1i64 << shift;
                                }
                                break;
                            }
                        }
                        Value::Num(v as u32)
                    }
                    DW_FORM_DATA4 | DW_FORM_ADDR | DW_FORM_REF4 => {
                        at += 4;
                        Value::Num(u32::from_be_bytes(info[at - 4..at].try_into().unwrap()))
                    }
                    DW_FORM_BLOCK1 => {
                        let len = usize::from(info[at]);
                        at += 1 + len;
                        Value::Block(info[at - len..at].to_vec())
                    }
                    other => panic!("form {other:#x}"),
                };
                die.attrs.push((attr, value));
            }
            if *children {
                stack.push(die);
            } else {
                match stack.last_mut() {
                    Some(parent) => parent.children.push(die),
                    None => root = Some(die),
                }
            }
        }
        assert!(stack.is_empty(), "every parent is closed");
        root.expect("a compile unit")
    }

    /// The compile unit of the ELF `build` makes for a code hunk with line
    /// info and the given `SRC6` block.
    ///
    /// The code is `nop`s with, at each function `SRC6` describes, the
    /// prologue it says it has: room on the stack for the locals, then a
    /// push of each saved register, so that the frame information can be
    /// worked out. See [`unit_with_code`] for any other code.
    fn unit_for(src6_hex: &str, code: usize, symbols: &[(&str, u32)]) -> (Die, Vec<ElfSection>) {
        unit_for_lines(src6_hex, code, &[(1, 0)], symbols)
    }

    /// As [`unit_for`], with these `(line, offset)` entries in the `LINE` block.
    fn unit_for_lines(
        src6_hex: &str,
        code: usize,
        lines: &[(u32, u32)],
        symbols: &[(&str, u32)],
    ) -> (Die, Vec<ElfSection>) {
        let module = sasc::parse(&crate::sasc_testdata::bytes(src6_hex)).unwrap();
        let mut bytes = code_of(&vec![0x4E71; code / 2]);
        for f in &module.functions {
            let mut words = Vec::new();
            let locals = f.frame - 4 * f.saved.len() as u16;
            if locals > 0 {
                words.extend([0x9EFC, locals]); // suba.w #locals,sp
            }
            for reg in &f.saved {
                words.push(0x2F00 | u16::from(*reg)); // move.l reg,-(sp)
            }
            let at = (module.base + f.offset) as usize;
            bytes[at..at + 2 * words.len()].copy_from_slice(&code_of(&words));
        }
        unit_with_code_lines(src6_hex, bytes, lines, symbols)
    }

    /// As [`unit_for`], with this code.
    fn unit_with_code(
        src6_hex: &str,
        code: Vec<u8>,
        symbols: &[(&str, u32)],
    ) -> (Die, Vec<ElfSection>) {
        unit_with_code_lines(src6_hex, code, &[(1, 0)], symbols)
    }

    fn unit_with_code_lines(
        src6_hex: &str,
        code: Vec<u8>,
        lines: &[(u32, u32)],
        symbols: &[(&str, u32)],
    ) -> (Die, Vec<ElfSection>) {
        let mut h = hunk(
            HunkKind::Code,
            0,
            vec![
                line_block("a.c", lines),
                crate::sasc_testdata::bytes(src6_hex),
            ],
            vec![symbol_block(symbols)],
        );
        h.reserved_size = code.len();
        h.data = code;
        let all = sections(&build(&file(h), &identity).unwrap());
        let die = parse_dies(section(&all, ".debug_abbrev"), section(&all, ".debug_info"));
        (die, all)
    }

    fn walk<'a>(die: &'a Die, out: &mut Vec<&'a Die>) {
        out.push(die);
        die.children.iter().for_each(|c| walk(c, out));
    }

    fn child<'a>(die: &'a Die, name: &str) -> &'a Die {
        die.children
            .iter()
            .find(|c| c.name() == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    fn type_of<'a>(unit: &'a Die, die: &Die) -> &'a Die {
        let target = die.num(DW_AT_TYPE);
        let mut all = Vec::new();
        walk(unit, &mut all);
        all.into_iter()
            .find(|d| d.offset == target)
            .unwrap_or_else(|| panic!("no DIE at {target}"))
    }

    #[test]
    fn functions_that_src6_described_get_their_parameters_and_locals_with_locations() {
        let (unit, _) = unit_for(src6::D, 0x2C, &[("_main", 0x16)]);
        let two = child(&unit, "two");
        assert_eq!(two.tag, DW_TAG_SUBPROGRAM);
        assert_eq!((two.num(DW_AT_LOW_PC), two.num(DW_AT_HIGH_PC)), (0, 0x16));
        assert_eq!(two.block(DW_AT_FRAME_BASE), [DW_OP_CALL_FRAME_CFA]);
        let n = child(two, "n");
        assert_eq!(n.tag, DW_TAG_FORMAL_PARAMETER);
        assert_eq!(n.block(DW_AT_LOCATION), [DW_OP_REG0 + 7], "in D7");
        let int = type_of(&unit, n);
        assert_eq!(
            (
                int.name().as_str(),
                int.num(DW_AT_BYTE_SIZE),
                int.num(DW_AT_ENCODING)
            ),
            ("int", 4, 5)
        );
        // `main` has no variables: a plain subprogram, from the symbol table's address.
        let main = child(&unit, "main");
        assert_eq!(
            (
                main.num(DW_AT_LOW_PC),
                main.num(DW_AT_HIGH_PC),
                main.children.len()
            ),
            (0x16, 0x2C, 0)
        );
    }

    #[test]
    fn a_stack_variable_is_an_offset_from_the_frame_base_4_below_the_entry_sp() {
        let (unit, _) = unit_for(src6::T, 0x40, &[]);
        let main = child(&unit, "main");
        // `c1` is at sp-4 on entry: the CFA is the entry sp + 4, so -8 from it.
        assert_eq!(child(main, "c1").block(DW_AT_LOCATION), [DW_OP_FBREG, 0x78]);
        // `i1` at sp-68 is -72: a two-byte signed LEB128.
        assert_eq!(
            child(main, "i1").block(DW_AT_LOCATION),
            [DW_OP_FBREG, 0xB8, 0x7F]
        );
        let names: Vec<String> = main.children.iter().map(Die::name).collect();
        assert_eq!(names.len(), 13);
        assert_eq!(child(main, "d1").tag, DW_TAG_VARIABLE);
    }

    #[test]
    fn structures_typedefs_pointers_and_arrays_become_types() {
        let (unit, _) = unit_for(src6::AGG, 0x80, &[]);
        let main = child(&unit, "main");
        let p = type_of(&unit, child(main, "p"));
        assert_eq!(
            (p.tag, p.name(), p.num(DW_AT_BYTE_SIZE)),
            (DW_TAG_STRUCTURE_TYPE, "pt".to_string(), 8)
        );
        let members: Vec<(String, u32, Vec<u8>)> = p
            .children
            .iter()
            .map(|m| {
                (
                    m.name(),
                    type_of(&unit, m).num(DW_AT_BYTE_SIZE),
                    m.block(DW_AT_DATA_MEMBER_LOCATION),
                )
            })
            .collect();
        assert_eq!(
            members,
            vec![
                ("x".to_string(), 4, vec![DW_OP_PLUS_UCONST, 0]),
                ("y".to_string(), 4, vec![DW_OP_PLUS_UCONST, 4])
            ]
        );
        let q = type_of(&unit, child(main, "q"));
        assert_eq!((q.tag, q.name()), (DW_TAG_TYPEDEF, "PT".to_string()));
        assert_eq!(
            type_of(&unit, q).offset,
            p.offset,
            "PT is a typedef of the same structure"
        );
        let arr = type_of(&unit, child(main, "arr"));
        assert_eq!(arr.tag, DW_TAG_ARRAY_TYPE);
        assert_eq!(
            arr.children[0].num(DW_AT_UPPER_BOUND),
            2,
            "int[3] ends at index 2"
        );
        let pp = type_of(&unit, child(main, "pp"));
        assert_eq!(
            (pp.tag, type_of(&unit, pp).offset),
            (DW_TAG_POINTER_TYPE, p.offset)
        );
        let name = type_of(&unit, child(main, "name"));
        assert_eq!(type_of(&unit, name).name(), "char");
    }

    #[test]
    fn a_tag_declared_and_not_defined_is_a_declaration_with_no_size_or_members() {
        let (unit, _) = unit_for(src6::INC, 0x40, &[]);
        let f = child(&unit, "f");
        // `struct sfwd *p`, and `union ufwd *q`.
        let sfwd = type_of(&unit, type_of(&unit, child(f, "p")));
        assert_eq!(
            (sfwd.tag, sfwd.name()),
            (DW_TAG_STRUCTURE_TYPE, "sfwd".to_string())
        );
        assert_eq!(sfwd.num(DW_AT_DECLARATION), 1);
        assert!(sfwd.attr(DW_AT_BYTE_SIZE).is_none() && sfwd.children.is_empty());
        let ufwd = type_of(&unit, type_of(&unit, child(f, "q")));
        assert_eq!(
            (ufwd.tag, ufwd.num(DW_AT_DECLARATION)),
            (DW_TAG_UNION_TYPE, 1)
        );
    }

    #[test]
    fn every_type_reference_points_at_a_die_including_a_structure_that_points_to_itself() {
        // `FILE` is `struct __iobuf`, which has a pointer to itself.
        let (unit, _) = unit_for(src6::FP, 0xF0, &[]);
        let mut all = Vec::new();
        walk(&unit, &mut all);
        let offsets: HashSet<u32> = all.iter().map(|d| d.offset).collect();
        let mut refs = 0;
        for die in &all {
            if let Some(Value::Num(target)) = die.attr(DW_AT_TYPE) {
                refs += 1;
                assert!(
                    offsets.contains(target),
                    "{die:?} refers to {target}, which is no DIE"
                );
            }
        }
        assert!(refs > 0);
        let self_referential = all.iter().find(|d| {
            d.tag == DW_TAG_STRUCTURE_TYPE
                && d.children.iter().any(|m| {
                    let t = type_of(&unit, m);
                    t.tag == DW_TAG_POINTER_TYPE && type_of(&unit, t).offset == d.offset
                })
        });
        assert!(
            self_referential.is_some(),
            "a structure with a pointer to itself"
        );
    }

    #[test]
    fn a_function_only_src6_knows_still_gets_a_symbol() {
        let (_, all) = unit_for(src6::D, 0x2C, &[("_main", 0x16)]);
        let strtab = section(&all, ".strtab");
        let text = String::from_utf8_lossy(strtab);
        assert!(
            text.contains("\0two\0") && text.contains("main"),
            "{text:?}"
        );
        let symtab = section(&all, ".symtab");
        assert_eq!(symtab.len(), 16 * 3, "the null symbol and two functions");
    }

    #[test]
    fn frame_information_is_written_only_when_src6_described_a_function() {
        let (_, with) = unit_for(src6::D, 0x2C, &[]);
        assert!(with.iter().any(|s| s.0 == ".debug_frame"));
        let f = file(hunk(
            HunkKind::Code,
            16,
            vec![line_block("a.c", &[(1, 0)])],
            vec![],
        ));
        let without = sections(&build(&f, &identity).unwrap());
        assert!(!without.iter().any(|s| s.0 == ".debug_frame"));
    }

    fn code_of(words: &[u16]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    #[test]
    fn the_cfa_moves_down_by_the_frame_once_the_prologue_has_made_its_room() {
        // move.l d7,-(sp); rts: one saved register, frame 4.
        let code = code_of(&[0x2F07, 0x4E75]);
        assert_eq!(
            frame_instructions(&code, 0, 4, 4, &[7]).unwrap(),
            // advance 2 bytes, CFA = sp+8, D7 at CFA-8 (offset 2 words from CFA)
            vec![0x41, 0x0E, 0x08, 0x87, 0x02]
        );
    }

    #[test]
    fn a_calls_pushed_arguments_are_in_the_cfa_until_they_are_popped() {
        // move.l d0,-(sp); bsr.w; addq.w #4,sp; rts, with no frame of its own.
        let code = code_of(&[0x2F00, 0x6100, 0x0010, 0x584F, 0x4E75]);
        assert_eq!(
            frame_instructions(&code, 0, 10, 0, &[]).unwrap(),
            vec![0x41, 0x0E, 0x08, 0x43, 0x0E, 0x04],
            "sp+8 from the call to just after the pop, then sp+4 again"
        );
    }

    #[test]
    fn a_call_followed_by_another_before_any_pop_gets_no_rows_but_the_last_call_does() {
        // SAS/C pushes for several calls and pops once, at the end: the
        // amount for each call is not known, so the first gets no row. The
        // second, with the pop after it, does: that is as far as this goes.
        let code = code_of(&[0x6100, 0x0010, 0x6100, 0x0010, 0x504F, 0x4E75]);
        assert_eq!(
            frame_instructions(&code, 0, 12, 0, &[]).unwrap(),
            vec![0x42, 0x0E, 0x0C, 0x43, 0x0E, 0x04],
            "sp+12 from the second call to its pop, then sp+4 again"
        );
        // No pop anywhere: no rows at all.
        let none = code_of(&[0x6100, 0x0010, 0x6100, 0x0010, 0x4E75]);
        assert_eq!(frame_instructions(&none, 0, 10, 0, &[]), Some(vec![]));
    }

    #[test]
    fn a_prologue_that_does_not_add_up_to_the_frame_gives_no_frame_information() {
        let code = code_of(&[0x4E71, 0x4E71, 0x4E75]);
        assert_eq!(frame_instructions(&code, 0, 6, 8, &[]), None);
        assert!(
            frame_instructions(&code, 0, 6, 4, &[7]).is_none(),
            "no push of 4 bytes found"
        );
    }

    #[test]
    fn stack_adjustments_of_every_prologue_form_are_counted() {
        assert_eq!(
            stack_change(&code_of(&[0x48E7, 0x3E00]), 0),
            Some((20, 4)),
            "movem.l of five registers"
        );
        assert_eq!(
            stack_change(&code_of(&[0x2F0D]), 0),
            Some((4, 2)),
            "move.l a5,-(sp)"
        );
        assert_eq!(
            stack_change(&code_of(&[0x594F]), 0),
            Some((4, 2)),
            "subq.w #4,sp"
        );
        assert_eq!(
            stack_change(&code_of(&[0x514F]), 0),
            Some((8, 2)),
            "subq #8,sp, encoded as 0"
        );
        assert_eq!(
            stack_change(&code_of(&[0x9EFC, 0x0028]), 0),
            Some((40, 4)),
            "suba.w #40,sp"
        );
        assert_eq!(
            stack_change(&code_of(&[0x9FFC, 0, 0x100]), 0),
            Some((256, 6)),
            "suba.l #256,sp"
        );
        assert_eq!(
            stack_change(&code_of(&[0x4FEF, 0xFFF0]), 0),
            Some((16, 4)),
            "lea -16(sp),sp"
        );
        assert_eq!(
            stack_change(&code_of(&[0x4FEF, 0x0010]), 0),
            None,
            "lea +16(sp),sp is a pop"
        );
        assert_eq!(stack_change(&code_of(&[0x4E75]), 0), None);
    }

    #[test]
    fn the_frame_table_has_a_cie_then_a_length_prefixed_fde_for_each_described_function() {
        let (_, all) = unit_for(src6::D, 0x2C, &[]);
        let frame = section(&all, ".debug_frame");
        let u32_at = |at: usize| u32::from_be_bytes(frame[at..at + 4].try_into().unwrap());
        let cie_len = u32_at(0) as usize;
        assert_eq!(u32_at(4), 0xFFFF_FFFF, "the CIE id");
        let mut at = 4 + cie_len;
        let mut ranges = Vec::new();
        while at < frame.len() {
            let len = u32_at(at) as usize;
            assert_eq!(u32_at(at + 4), 0, "points at the CIE");
            ranges.push((u32_at(at + 8), u32_at(at + 12)));
            at += 4 + len;
        }
        assert_eq!(at, frame.len(), "no stray bytes");
        assert_eq!(ranges, vec![(0, 0x16), (0x16, 0x16)], "`two`, then `main`");
    }

    #[test]
    fn a_function_whose_prologue_is_not_recognised_has_no_frame_table_and_no_stack_variables() {
        // `two` has `n` in D7 and frame 4; `main` has no variables. Code that
        // is all `nop`s has no prologue for the frame to be found from.
        let nops = code_of(&[0x4E71; 22]);
        let (unit, all) = unit_with_code(src6::D, nops, &[]);
        let two = child(&unit, "two");
        assert_eq!(
            child(two, "n").block(DW_AT_LOCATION),
            [DW_OP_REG0 + 7],
            "a register needs no frame"
        );
        let frame = section(&all, ".debug_frame");
        let cie_len = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(
            frame.len(),
            4 + cie_len + 16,
            "the CIE, and an FDE for `main` only, which has no frame"
        );

        // `T`'s variables are all on the stack: with no frame table they are left out.
        let (unit, _) = unit_with_code(src6::T, code_of(&[0x4E71; 32]), &[]);
        assert!(child(&unit, "main").children.is_empty());
    }

    #[test]
    fn pointer_to_pointer_pointers_to_arrays_arrays_of_pointers_and_matrices_decode() {
        let m = sasc::parse(&crate::sasc_testdata::bytes(src6::P5)).unwrap();
        let types = &m.types;
        let var = |name: &str| {
            m.functions[0]
                .params
                .iter()
                .chain(&m.functions[0].autos)
                .find(|v| v.name == name)
                .unwrap_or_else(|| panic!("no {name}"))
                .ty
                .clone()
        };
        let ptr = |t| sasc::Type::Pointer(Box::new(t));
        let arr = |t, n| sasc::Type::Array(Box::new(t), Some(n));
        let (char_, int) = (sasc::Type::Base(0x00), sasc::Type::Base(0x02));
        assert_eq!(var("argv"), ptr(ptr(char_.clone())), "char **argv");
        assert_eq!(var("a"), arr(ptr(char_.clone()), 3), "char *a[3]");
        assert_eq!(var("pa"), ptr(arr(char_, 3)), "char (*pa)[3]");
        assert_eq!(var("m"), arr(arr(int.clone(), 3), 2), "int m[2][3]");
        assert_eq!(var("ip"), arr(arr(ptr(int), 4), 2), "int *ip[2][4]");
        let sasc::Type::Pointer(inner) = var("sp") else {
            panic!("struct s **sp")
        };
        assert!(matches!(*inner, sasc::Type::Pointer(_)));
        let _ = types;
    }

    // --- File-scope variables ---

    /// `GLOB` as linked: the module's 44 bytes of code, then one data hunk
    /// of 100 bytes whose reserved size, 224, includes the BSS after it, as
    /// SAS/C's default layout has it. The exported variables' symbols are
    /// at their module offsets plus the two bases (data at 0, BSS at 152).
    fn glob_file(data_symbols: &[(&str, u32)]) -> HunkFile {
        let mut code = hunk(
            HunkKind::Code,
            44,
            vec![
                line_block("a.c", &[(1, 0)]),
                crate::sasc_testdata::bytes(src6::GLOB),
            ],
            vec![],
        );
        code.reserved_size = 44;
        let mut data = hunk(
            HunkKind::Data,
            100,
            vec![],
            vec![symbol_block(data_symbols)],
        );
        data.reserved_size = 224;
        HunkFile {
            hunks: vec![code, data],
            overlay: None,
        }
    }

    const GLOB_SYMBOLS: [(&str, u32); 5] = [
        ("_init", 0),
        ("_ext", 8),
        ("_g", 152),
        ("_gp", 160),
        ("_buf", 168),
    ];

    fn placed(file: &HunkFile) -> Vec<(String, u32, bool)> {
        let modules: Vec<Module> = file.hunks[0]
            .debug_blocks
            .iter()
            .filter(|b| sasc::is_src6(b))
            .filter_map(|b| sasc::parse(b))
            .collect();
        let mut out: Vec<(String, u32, bool)> = locate_globals(file, &modules, None)
            .0
            .into_iter()
            .map(|g| (g.name, g.address, g.external))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_modules_data_and_bss_are_placed_from_the_symbols_of_its_exported_variables() {
        // The data hunk is linked at 44, after the code: so `init` is 44,
        // and the BSS part starts 152 further on, where `g` is.
        let got = placed(&glob_file(&GLOB_SYMBOLS));
        let row = |n: &str, a, e| (n.to_string(), a, e);
        assert_eq!(
            got,
            [
                row("buf", 44 + 168, true),
                row("ext", 44 + 8, true),
                row("g", 44 + 152, true),
                row("gp", 44 + 160, true),
                row("init", 44, true),
                row("sinit", 44 + 4, false),
                // A `static` has no symbol: it takes the base of its kind, BSS here.
                row("stat_", 44 + 152 + 4, false),
            ]
        );
    }

    #[test]
    fn a_kind_with_no_exported_variable_or_with_disagreeing_ones_has_no_base() {
        // Only the data variables have symbols: the BSS ones have no base.
        let got = placed(&glob_file(&[("_init", 0), ("_ext", 8)]));
        let names: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
        assert_eq!(names, ["ext", "init", "sinit"]);
        // Two BSS symbols that imply different bases: none of them is placed.
        let got = placed(&glob_file(&[("_init", 0), ("_g", 152), ("_buf", 169)]));
        let names: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
        assert_eq!(
            names,
            ["ext", "init", "sinit"],
            "the data ones, from `init`'s base"
        );
        assert!(
            placed(&glob_file(&[])).is_empty(),
            "no symbols (not linked with ADDSYM)"
        );
    }

    #[test]
    fn only_the_first_data_hunk_and_the_first_bss_hunk_have_a_section() {
        // gdb moves a kind of hunk by one offset, for the first of it, so
        // variables in a second data hunk are left out.
        let mut file = glob_file(&GLOB_SYMBOLS);
        let mut second = hunk(HunkKind::Data, 100, vec![], vec![]);
        second.reserved_size = 100;
        file.hunks.push(second);
        let (variables, sections) = locate_globals(
            &file,
            &[sasc::parse(&crate::sasc_testdata::bytes(src6::GLOB)).unwrap()],
            None,
        );
        assert_eq!(variables.len(), 7);
        assert_eq!(sections.len(), 1);
        assert_eq!(
            (sections[0].name, sections[0].address, sections[0].size),
            (".data", 44, 224)
        );
        // The symbols now in the second data hunk: nothing is placed.
        let mut moved = glob_file(&[]);
        moved.hunks.truncate(1);
        let mut a = hunk(HunkKind::Data, 100, vec![], vec![]);
        a.reserved_size = 8;
        let mut b = hunk(
            HunkKind::Data,
            100,
            vec![],
            vec![symbol_block(&GLOB_SYMBOLS)],
        );
        b.reserved_size = 224;
        moved.hunks.extend([a, b]);
        assert!(placed(&moved).is_empty());
    }

    #[test]
    fn globals_are_variables_with_addresses_and_the_exported_ones_are_external() {
        let file = glob_file(&GLOB_SYMBOLS);
        let all = sections(&build(&file, &identity).unwrap());
        let unit = parse_dies(section(&all, ".debug_abbrev"), section(&all, ".debug_info"));
        let variable = |name: &str| {
            let v = unit
                .children
                .iter()
                .find(|c| c.tag == DW_TAG_VARIABLE && c.name() == name);
            v.unwrap_or_else(|| panic!("no {name}"))
        };
        let address = |v: &Die| {
            let block = v.block(DW_AT_LOCATION);
            assert_eq!(block[0], DW_OP_ADDR);
            u32::from_be_bytes(block[1..5].try_into().unwrap())
        };
        assert_eq!(address(variable("init")), 44);
        assert_eq!(address(variable("g")), 44 + 152);
        assert_eq!(address(variable("sinit")), 48);
        assert!(variable("g").attr(DW_AT_EXTERNAL).is_some());
        assert!(
            variable("sinit").attr(DW_AT_EXTERNAL).is_none(),
            "a static is not external"
        );
        let gp = type_of(&unit, variable("gp"));
        assert_eq!(
            (gp.tag, gp.name()),
            (DW_TAG_STRUCTURE_TYPE, "pt".to_string())
        );
        assert_eq!(type_of(&unit, variable("buf")).tag, DW_TAG_ARRAY_TYPE);
    }

    #[test]
    fn the_data_hunk_is_a_section_with_no_contents_at_its_linked_address() {
        let file = glob_file(&GLOB_SYMBOLS);
        let elf = build(&file, &identity).unwrap();
        let u32_at = |at: usize| u32::from_be_bytes(elf[at..at + 4].try_into().unwrap());
        let shoff = u32_at(32) as usize;
        let count = usize::from(u16::from_be_bytes(elf[48..50].try_into().unwrap()));
        let all = sections(&elf);
        let index = all
            .iter()
            .position(|s| s.0 == ".data")
            .expect("a .data section");
        let header = shoff + 40 * index;
        assert_eq!(u32_at(header + 4), 8, "SHT_NOBITS");
        assert_eq!(u32_at(header + 8), 3, "ALLOC | WRITE");
        assert_eq!(
            u32_at(header + 12),
            44,
            "the linked address: after the 44 bytes of code"
        );
        assert_eq!(u32_at(header + 20), 224, "the hunk's whole reserved size");
        assert_eq!(
            all.last().unwrap().0,
            ".shstrtab",
            "still the last, as the header says"
        );
        assert_eq!(count, all.len());
    }

    #[test]
    fn a_68020_bsr_long_is_six_bytes_and_a_negative_immediate_is_not_a_pop() {
        assert_eq!(
            call_end(&code_of(&[0x61FF, 0, 0x0100]), 0),
            Some(6),
            "bsr.l"
        );
        assert_eq!(call_end(&code_of(&[0x6100, 0x0010]), 0), Some(4), "bsr.w");
        assert_eq!(call_end(&code_of(&[0x6104]), 0), Some(2), "bsr.s");
        assert_eq!(
            cleanup(&code_of(&[0xDEFC, 0x0010]), 0),
            (16, 4),
            "adda.w #16,sp"
        );
        assert_eq!(
            cleanup(&code_of(&[0xDEFC, 0x8000]), 0),
            (0, 0),
            "adda.w #-32768,sp pushes"
        );
        assert_eq!(
            cleanup(&code_of(&[0xDFFC, 0, 0x20]), 0),
            (32, 6),
            "adda.l #32,sp"
        );
        assert_eq!(cleanup(&code_of(&[0xDFFC, 0x8000, 0]), 0), (0, 0));
        assert_eq!(
            stack_change(&code_of(&[0x9EFC, 0x8000]), 0),
            None,
            "suba.w #-32768,sp pops"
        );
    }

    #[test]
    fn a_function_no_symbol_exports_is_not_external() {
        let (unit, _) = unit_for(src6::D, 0x2C, &[("_main", 0x16)]);
        // `two` is `static`: no symbol, and it has a parameter.
        assert_eq!(
            child(&unit, "two").attr(DW_AT_EXTERNAL),
            Some(&Value::Num(0))
        );
        assert_eq!(
            child(&unit, "main").attr(DW_AT_EXTERNAL),
            Some(&Value::Num(1))
        );
    }

    #[test]
    fn a_function_that_ends_before_it_starts_has_no_negative_size() {
        // A damaged block: `main` is said to start at 0x16 of a 0x10-byte hunk.
        let (unit, all) = unit_with_code(src6::D, code_of(&[0x4E71; 8]), &[]);
        let functions: Vec<&Die> = unit
            .children
            .iter()
            .filter(|c| c.tag == DW_TAG_SUBPROGRAM)
            .collect();
        assert!(!functions.is_empty());
        assert!(
            functions
                .iter()
                .all(|c| c.num(DW_AT_HIGH_PC) >= c.num(DW_AT_LOW_PC))
        );
        assert!(!section(&all, ".symtab").is_empty());
    }

    // --- Unions, enumerations, bit-fields, void and function types ---

    /// The type DIE the variable `name` of `main`'s (or the first function's)
    /// children has.
    fn var_type<'a>(unit: &'a Die, function: &str, name: &str) -> &'a Die {
        type_of(unit, child(child(unit, function), name))
    }

    fn members(die: &Die) -> Vec<&Die> {
        die.children.iter().collect()
    }

    #[test]
    fn a_union_is_a_union_type_with_its_members_at_offset_zero() {
        let (unit, _) = unit_for(src6::UN, 0x100, &[]);
        let u = var_type(&unit, "main", "b");
        assert_eq!(
            (u.tag, u.name(), u.num(DW_AT_BYTE_SIZE)),
            (DW_TAG_UNION_TYPE, "u2".to_string(), 8)
        );
        let at = |m: &&Die| m.block(DW_AT_DATA_MEMBER_LOCATION);
        assert!(members(u).iter().all(|m| at(m) == [DW_OP_PLUS_UCONST, 0]));
        // A structure that contains a union is still a structure.
        let g = var_type(&unit, "main", "g");
        assert_eq!((g.tag, g.name()), (DW_TAG_STRUCTURE_TYPE, "s4".to_string()));
        assert_eq!(type_of(&unit, members(g)[0]).tag, DW_TAG_UNION_TYPE);
    }

    #[test]
    fn an_enumeration_has_its_enumerators_with_signed_values() {
        let (unit, _) = unit_for(src6::UN, 0x100, &[]);
        let e = var_type(&unit, "main", "h");
        assert_eq!(
            (e.tag, e.name(), e.num(DW_AT_BYTE_SIZE)),
            (DW_TAG_ENUMERATION_TYPE, "e1".to_string(), 4)
        );
        let got: Vec<(String, u32)> = e
            .children
            .iter()
            .map(|c| (c.name(), c.num(DW_AT_CONST_VALUE)))
            .collect();
        assert_eq!(
            got,
            [
                ("A".to_string(), 0),
                ("B".to_string(), 5),
                ("C".to_string(), -2i32 as u32)
            ]
        );
        assert!(e.children.iter().all(|c| c.tag == DW_TAG_ENUMERATOR));
    }

    #[test]
    fn a_bit_field_member_has_a_width_and_a_bit_offset_from_the_start_of_the_structure() {
        let (unit, _) = unit_for(src6::BF, 0x100, &[]);
        // Not every variable is in registers: `p`, `q` and `r` are the structures.
        let b3 = var_type(&unit, "main", "r");
        let got: Vec<(String, Option<u32>, Option<u32>)> = members(b3)
            .iter()
            .map(|m| {
                let n = |code| match m.attr(code) {
                    Some(Value::Num(n)) => Some(*n),
                    _ => None,
                };
                (m.name(), n(DW_AT_BIT_SIZE), n(DW_AT_DATA_BIT_OFFSET))
            })
            .collect();
        // `pad` is an ordinary member; `x:4` is at byte 2 (bit 16), `y:12` 4
        // bits on, and `z:20` at byte 6 (bit 48).
        assert_eq!(
            got,
            [
                ("pad".to_string(), None, None),
                ("x".to_string(), Some(4), Some(16)),
                ("y".to_string(), Some(12), Some(20)),
                ("z".to_string(), Some(20), Some(48)),
            ]
        );
        let b2 = var_type(&unit, "main", "q");
        let last = members(b2).into_iter().last().unwrap();
        assert_eq!(
            (
                last.name(),
                last.num(DW_AT_BIT_SIZE),
                last.num(DW_AT_DATA_BIT_OFFSET)
            ),
            ("h".to_string(), 5, 23)
        );
    }

    #[test]
    fn void_pointers_and_function_pointers_leave_the_type_out_where_it_is_void() {
        let (unit, _) = unit_for(src6::VD, 0x200, &[]);
        let p = var_type(&unit, "run", "p");
        assert_eq!(p.tag, DW_TAG_POINTER_TYPE);
        assert!(p.attr(DW_AT_TYPE).is_none(), "void *");
        // `void (*f)(void)`: a pointer to a function with no return type.
        let f = var_type(&unit, "run", "f");
        assert_eq!(f.tag, DW_TAG_POINTER_TYPE);
        let function = type_of(&unit, f);
        assert_eq!(function.tag, DW_TAG_SUBROUTINE_TYPE);
        assert!(function.attr(DW_AT_TYPE).is_none());
        // `int (*cmp)(...)` in a structure returns an `int`.
        let n = var_type(&unit, "run", "n");
        let node = type_of(&unit, n);
        let cmp = members(node)
            .into_iter()
            .find(|m| m.name() == "cmp")
            .unwrap();
        let sub = type_of(&unit, type_of(&unit, cmp));
        assert_eq!(sub.tag, DW_TAG_SUBROUTINE_TYPE);
        assert_eq!(type_of(&unit, sub).name(), "int");
        // A typedef of a pointer to a function.
        let h = var_type(&unit, "run", "h");
        assert_eq!((h.tag, h.name()), (DW_TAG_TYPEDEF, "handler".to_string()));
    }

    #[test]
    fn every_reference_still_points_at_a_die_with_all_the_new_types() {
        for block in [src6::TY, src6::UN, src6::VD, src6::BF] {
            let (unit, _) = unit_for(block, 0x200, &[]);
            let mut all = Vec::new();
            walk(&unit, &mut all);
            let offsets: HashSet<u32> = all.iter().map(|d| d.offset).collect();
            for die in &all {
                if let Some(Value::Num(target)) = die.attr(DW_AT_TYPE) {
                    assert!(offsets.contains(target), "{die:?}");
                }
            }
        }
    }

    #[test]
    fn a_function_static_is_a_variable_of_the_function_at_its_modules_data_or_bss_offset() {
        // `exported` is at data 0 and `exp_bss` at BSS 4. The data hunk is
        // linked after 128 bytes of code, with the module's BSS 100 bytes in.
        let mut code = hunk(
            HunkKind::Code,
            128,
            vec![
                line_block("a.c", &[(1, 0)]),
                crate::sasc_testdata::bytes(src6::ST2),
            ],
            vec![],
        );
        code.reserved_size = 128;
        let mut data = hunk(
            HunkKind::Data,
            100,
            vec![],
            vec![symbol_block(&[("_exported", 0), ("_exp_bss", 104)])],
        );
        data.reserved_size = 200;
        let file = HunkFile {
            hunks: vec![code, data],
            overlay: None,
        };
        let all = sections(&build(&file, &identity).unwrap());
        let unit = parse_dies(section(&all, ".debug_abbrev"), section(&all, ".debug_info"));
        let address = |v: &Die| {
            let b = v.block(DW_AT_LOCATION);
            assert_eq!(b[0], DW_OP_ADDR);
            u32::from_be_bytes(b[1..5].try_into().unwrap())
        };
        let f1 = child(&unit, "f1");
        // `counter` is in BSS at 0 and `table` in data at 4: 128 + 100 + 0 and 128 + 0 + 4.
        assert_eq!(address(child(f1, "counter")), 128 + 100);
        assert_eq!(address(child(f1, "table")), 128 + 4);
        assert!(
            child(f1, "counter").attr(DW_AT_EXTERNAL).is_none(),
            "a static"
        );
        // They are in the function's scope, not the file's, with its parameter (`local`,
        // on the stack, needs a frame table, and this code has no prologue).
        assert!(!unit.children.iter().any(|c| c.name() == "counter"));
        assert_eq!(child(f1, "a").tag, DW_TAG_FORMAL_PARAMETER);
        assert_eq!(type_of(&unit, child(f1, "table")).tag, DW_TAG_ARRAY_TYPE);
        // The exported ones are at file scope.
        assert_eq!(address(child(&unit, "exported")), 128);
        assert_eq!(address(child(&unit, "exp_bss")), 128 + 100 + 4);
    }

    // --- Blocks, and the FP registers of a prologue ---

    fn blocks_of(die: &Die) -> Vec<&Die> {
        die.children
            .iter()
            .filter(|c| c.tag == DW_TAG_LEXICAL_BLOCK)
            .collect()
    }

    fn range(die: &Die) -> (u32, u32) {
        (die.num(DW_AT_LOW_PC), die.num(DW_AT_HIGH_PC))
    }

    /// `(line, offset)` for each of `lines`, at `2 * (line - first)`.
    fn spread(lines: &[u32], first: u32) -> Vec<(u32, u32)> {
        lines.iter().map(|&l| (l, 2 * (l - first))).collect()
    }

    #[test]
    fn a_block_is_a_lexical_block_over_the_code_of_its_lines_with_its_own_variables() {
        // `f`'s two blocks are at lines 11 to 15 and 17 to 19, and each declares `inner`.
        let m = sasc::parse(&crate::sasc_testdata::bytes(src6::SC2)).unwrap();
        assert!(
            m.functions[1].offset >= 0x30,
            "`main` is after the code used here"
        );
        let lines = spread(&[4, 7, 10, 11, 15, 17, 19, 22], 4);
        let (unit, _) = unit_for_lines(src6::SC2, 0x100, &lines, &[]);
        let f = child(&unit, "f");
        let blocks = blocks_of(f);
        // From the first instruction of line 11 to the next one with another line.
        assert_eq!(
            blocks.iter().map(|b| range(b)).collect::<Vec<_>>(),
            [(14, 26), (26, 36)]
        );
        let first = members(blocks[0]);
        assert_eq!(
            first.iter().map(|v| v.name()).collect::<Vec<_>>(),
            ["inner", "s2"]
        );
        assert_eq!(type_of(&unit, first[0]).name(), "int");
        assert_eq!(type_of(&unit, first[1]).name(), "lt");
        assert_eq!(type_of(&unit, members(blocks[1])[0]).name(), "char");
        // The function's own variables are not in them.
        assert!(f.children.iter().any(|c| c.name() == "t"));
        assert!(
            !blocks
                .iter()
                .any(|b| b.children.iter().any(|v| v.name() == "t"))
        );
    }

    #[test]
    fn blocks_nest_as_lexical_blocks_in_lexical_blocks() {
        let m = sasc::parse(&crate::sasc_testdata::bytes(src6::BK)).unwrap();
        let lines = spread(&[4, 5, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26], 4);
        assert!(
            m.functions[1].offset as usize > 2 * 22,
            "`h` is after the code used here"
        );
        let (unit, _) = unit_for_lines(src6::BK, 0x200, &lines, &[]);
        let g = child(&unit, "g");
        let top = blocks_of(g);
        assert_eq!(top.len(), 2, "b1 and c1");
        let b1_children = blocks_of(top[0]);
        assert_eq!(b1_children.len(), 2, "b2 and b2b inside b1");
        assert_eq!(blocks_of(b1_children[0]).len(), 1, "b3 inside b2");
        assert_eq!(members(blocks_of(b1_children[0])[0])[0].name(), "b3");
        assert_eq!(members(top[1])[0].name(), "c1");
        // Inside their parents' code.
        let (lo, hi) = range(top[0]);
        for b in &b1_children {
            let (l, h) = range(b);
            assert!(lo <= l && h <= hi, "{:?} in {:?}", (l, h), (lo, hi));
        }
    }

    #[test]
    fn a_block_with_no_code_of_its_own_gives_its_blocks_to_the_one_around_it() {
        // No instruction has a line of `b1`'s 6 to 20, so the block is not, and
        // neither is `b2b`. The line 22 to 24 block is.
        let lines = spread(&[4, 5, 22, 24, 26], 4);
        let (unit, _) = unit_for_lines(src6::BK, 0x200, &lines, &[]);
        let g = child(&unit, "g");
        let blocks = blocks_of(g);
        assert_eq!(blocks.len(), 1);
        assert_eq!(members(blocks[0])[0].name(), "c1");
    }

    #[test]
    fn the_fp_registers_a_prologue_saves_are_part_of_its_frame() {
        // `fmovem.x fp6-fp7,-(sp)` pushes 12 bytes for each register.
        assert_eq!(stack_change(&code_of(&[0xF227, 0xE0C0]), 0), Some((24, 4)));
        assert_eq!(stack_change(&code_of(&[0xF227, 0xE001]), 0), Some((12, 4)));
        // A mask that is not a static list for -(sp) is not one of these.
        assert_eq!(stack_change(&code_of(&[0xF227, 0xF0C0]), 0), None);
        // `subq.w #4,sp; fmovem.x fp6-fp7,-(sp); move.l d7,-(sp)`: the frame of `fd`
        // built with a 68881, 4 + 24 + 4 = 32 bytes with D7 saved.
        let code = code_of(&[0x594F, 0xF227, 0xE0C0, 0x2F07, 0x4E75]);
        assert_eq!(
            frame_instructions(&code, 0, 10, 32, &[7]),
            Some(vec![0x44, 0x0E, 0x24, 0x87, 0x09]),
            "advance 8 bytes; CFA = sp + 36; D7 at the bottom of the frame"
        );
    }

    // --- More than one code hunk ---

    fn hunks_file(hunks: Vec<Hunk>) -> HunkFile {
        HunkFile {
            hunks,
            overlay: None,
        }
    }

    #[test]
    fn each_code_hunk_with_line_info_has_a_file_of_its_own() {
        let mut data = hunk(HunkKind::Data, 16, vec![], vec![]);
        data.reserved_size = 16;
        let file = hunks_file(vec![
            hunk(
                HunkKind::Code,
                16,
                vec![line_block("a.c", &[(1, 0)])],
                vec![],
            ),
            hunk(
                HunkKind::Code,
                16,
                vec![line_block("b.c", &[(7, 0), (8, 4)])],
                vec![],
            ),
            data,
            hunk(HunkKind::Code, 8, vec![], vec![symbol_block(&[("_x", 0)])]),
            hunk(
                HunkKind::Code,
                8,
                vec![line_block("c.c", &[(9, 0)])],
                vec![],
            ),
        ]);
        let files = build_all(&file, &identity, None);
        let got: Vec<(&str, usize)> = files.iter().map(|f| (f.path.as_str(), f.hunk)).collect();
        assert_eq!(
            got,
            [
                (PROGRAM_PATH, 0),
                ("/volamos/hunk1.elf", 1),
                ("/volamos/hunk4.elf", 4),
            ],
            "not the data hunk, and not the code hunk with no line information"
        );
    }

    #[test]
    fn a_later_hunks_file_has_the_lines_of_its_own_hunk_from_zero() {
        let file = hunks_file(vec![
            hunk(
                HunkKind::Code,
                16,
                vec![line_block("a.c", &[(1, 0)])],
                vec![],
            ),
            hunk(
                HunkKind::Code,
                16,
                vec![line_block("b.c", &[(7, 0), (8, 4), (9, 8)])],
                vec![symbol_block(&[("helper", 0)])],
            ),
        ]);
        let files = build_all(&file, &identity, None);
        let all = sections(&files[1].elf);
        assert_eq!(
            decode_lines(section(&all, ".debug_line")),
            [
                ("b.c".to_string(), 7, 0),
                ("b.c".to_string(), 8, 4),
                ("b.c".to_string(), 9, 8),
                ("end".to_string(), 0, 16),
            ],
            "offsets in the hunk: gdb is told where the hunk was loaded"
        );
        assert_eq!(section(&all, ".text"), file.hunks[1].data.as_slice());
        assert!(String::from_utf8_lossy(section(&all, ".strtab")).contains("helper"));
        // The first hunk's file is what `build` makes of it.
        assert_eq!(Some(files[0].elf.clone()), build(&file, &identity));
    }

    #[test]
    fn the_variables_of_every_hunks_modules_are_in_the_first_hunks_file() {
        // `GLOB`'s module is in the second code hunk, and its variables are in
        // the data hunk: where they are does not depend on the hunk the module
        // is in, so the first file has them, and the second, which is that
        // hunk's code, has none.
        let first = hunk(
            HunkKind::Code,
            128,
            vec![line_block("a.c", &[(1, 0)])],
            vec![],
        );
        let second = hunk(
            HunkKind::Code,
            128,
            vec![
                line_block("b.c", &[(1, 0)]),
                crate::sasc_testdata::bytes(src6::GLOB),
            ],
            vec![],
        );
        let mut data = hunk(
            HunkKind::Data,
            100,
            vec![],
            vec![symbol_block(&GLOB_SYMBOLS)],
        );
        data.reserved_size = 224;
        let file = hunks_file(vec![first, second, data]);
        let files = build_all(&file, &identity, None);
        assert_eq!(files.len(), 2);
        let variables = |f: &SymbolFile| -> Vec<String> {
            let all = sections(&f.elf);
            let unit = parse_dies(section(&all, ".debug_abbrev"), section(&all, ".debug_info"));
            let mut names: Vec<String> = unit
                .children
                .iter()
                .filter(|c| c.tag == DW_TAG_VARIABLE)
                .map(Die::name)
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            variables(&files[0]),
            ["buf", "ext", "g", "gp", "init", "sinit", "stat_"]
        );
        assert!(files[0].is_program && !files[1].is_program);
        assert!(variables(&files[1]).is_empty());
        assert!(
            sections(&files[0].elf).iter().any(|s| s.0 == ".data"),
            "and the section they are in"
        );
        assert!(!sections(&files[1].elf).iter().any(|s| s.0 == ".data"));
    }

    #[test]
    fn the_unit_is_dwarf_4_only_when_a_bit_field_needs_it() {
        let version = |info: &[u8]| u16::from_be_bytes([info[4], info[5]]);
        let (_, plain) = unit_for(src6::D, 0x2C, &[]);
        assert_eq!(version(section(&plain, ".debug_info")), 2);
        // `TY`'s `main` has a structure with bit-fields.
        let (_, bits) = unit_for(src6::TY, 0x100, &[]);
        assert_eq!(version(section(&bits, ".debug_info")), 4);
    }

    #[test]
    fn a_first_hunk_that_is_not_code_leaves_the_code_hunks_as_files_of_their_own() {
        let mut data = hunk(HunkKind::Data, 8, vec![], vec![]);
        data.reserved_size = 8;
        let file = hunks_file(vec![
            data,
            hunk(
                HunkKind::Code,
                16,
                vec![line_block("a.c", &[(1, 0)])],
                vec![],
            ),
        ]);
        let files = build_all(&file, &identity, None);
        let got: Vec<(&str, usize)> = files.iter().map(|f| (f.path.as_str(), f.hunk)).collect();
        assert_eq!(
            got,
            [("/volamos/hunk1.elf", 1)],
            "no program file: qOffsets text is for hunk 1"
        );
    }

    const STATICS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/sasc_statics");

    /// Where `locate_globals` puts the variables of the `sasc_statics`
    /// fixture, with the map beside it or without.
    fn statics_placed(map: Option<&str>) -> Vec<(String, u32)> {
        let file = crate::loader::parse(&std::fs::read(STATICS).unwrap()).unwrap();
        let modules: Vec<Module> = file.hunks[0]
            .debug_blocks
            .iter()
            .filter(|b| sasc::is_src6(b))
            .filter_map(|b| sasc::parse(b))
            .collect();
        let map = map.and_then(LinkMap::parse);
        let map = map.filter(|m| m.fits(&file));
        let mut out: Vec<(String, u32)> = locate_globals(&file, &modules, map.as_ref())
            .0
            .into_iter()
            .map(|g| (g.name, g.address))
            .collect();
        out.sort();
        out
    }

    fn statics_map() -> String {
        std::fs::read_to_string(format!("{STATICS}.map")).unwrap()
    }

    #[test]
    fn without_a_map_a_module_with_no_exported_variable_of_a_kind_has_none_placed() {
        // `sasc_statics.c` exports `e1` (BSS), so its BSS is placed, `z1` with
        // it; its `static` data `d1`, and everything of `sasc_statics2.c`,
        // which has nothing exported, are not.
        assert_eq!(
            statics_placed(None),
            [("e1".to_string(), 1640), ("z1".to_string(), 1644)]
        );
    }

    #[test]
    fn a_link_map_places_the_statics_of_a_module_that_exports_nothing() {
        // The data hunk is linked at 1492. The map has `sasc_statics.o`'s data
        // at 0 and BSS at 0x94 (148), `sasc_statics2.o`'s at 4 and 0x9c (156).
        let row = |n: &str, a| (n.to_string(), a);
        assert_eq!(
            statics_placed(Some(&statics_map())),
            [
                row("d1", 1492),
                row("d2", 1492 + 4),
                row("e1", 1492 + 148),
                row("z1", 1492 + 148 + 4),
                row("z2", 1492 + 156),
            ]
        );
    }

    #[test]
    fn a_kind_the_map_does_not_give_keeps_its_symbols_base() {
        // The map has no BSS row for `sasc_statics.o`: its BSS is placed from
        // `e1`'s symbol as without a map, and the rest is from the map.
        let map: String = statics_map()
            .lines()
            .filter(|l| !(l.contains("sasc_statics.o") && l.contains(" bss ")))
            .map(|l| format!("{l}\n"))
            .collect();
        let row = |n: &str, a| (n.to_string(), a);
        assert_eq!(
            statics_placed(Some(&map)),
            [
                row("d1", 1492),
                row("d2", 1492 + 4),
                row("e1", 1492 + 148),
                row("z1", 1492 + 148 + 4),
                row("z2", 1492 + 156),
            ]
        );
    }

    #[test]
    fn a_module_the_map_lists_with_another_code_size_is_left_to_its_symbols() {
        // `sasc_statics.o`'s code is 0x28 bytes in this link. A map that says
        // 0x30 is of another link of it: its row is not the module, which
        // goes back to the symbols (here `e1` and `z1`), while the module
        // the map is right about is still placed from it.
        let map = statics_map().replace(
            "code          2a0    0       28",
            "code          2a0    0       30",
        );
        assert_ne!(map, statics_map());
        let row = |n: &str, a| (n.to_string(), a);
        assert_eq!(
            statics_placed(Some(&map)),
            [
                row("d2", 1492 + 4),
                row("e1", 1492 + 148),
                row("z1", 1492 + 148 + 4),
                row("z2", 1492 + 156),
            ]
        );
    }

    #[test]
    fn a_map_of_another_link_of_the_program_is_not_used() {
        // The data hunk's size in the map is not the executable's: the map
        // is from an earlier link, and its offsets would be wrong.
        let stale = statics_map().replace("__MERGED       60", "__MERGED       64");
        assert_ne!(stale, statics_map());
        assert_eq!(statics_placed(Some(&stale)), statics_placed(None));
        // A map that isn't one at all is the same as none.
        assert_eq!(statics_placed(Some("hello\n")), statics_placed(None));
    }
}
