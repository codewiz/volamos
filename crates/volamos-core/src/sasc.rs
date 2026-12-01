//! Decoder for the SAS/C 6.x `SRC6` debug block (issue #493).
//!
//! SAS/C (6.58 checked) writes symbolic debug information as a
//! `HUNK_DEBUG` block tagged `SRC6`, alongside the `LINE` blocks, when
//! compiled with `DEBUG=SYMBOL` or above. The format is not documented
//! anywhere public; it was reverse engineered from compiler output, with
//! SAS's own `dumpobj -d` (V6.50) as the oracle. See
//! `userdocs/SAS-C-Debug-Format.md`, which is the authority for the layout.
//!
//! What is decoded: the module header, the function list, and each
//! function's parameters and locals: name, where it lives, and its type
//! (the basic types, pointers, arrays, structures with their members, and
//! typedefs of these, to any depth of pointers and arrays), and the
//! file-scope variables this module defines, with where in its data or BSS
//! they are. Not decoded:
//! unions, bit-fields, arrays in structures and function types. A variable of a type this can't
//! describe is left out, and so is a chain of variables that stops at a
//! record of a kind whose length is not known.
//!
//! Block layout (the payload of one `HUNK_DEBUG`; big-endian):
//!
//! ```text
//! u32  base offset (of this module's code in the hunk, after linking)
//! 'SRC6'
//! u32  code size of the module
//! u32  symbol area size
//! u32  length of the source file name, padded to a longword
//! ...  the name
//! ...  the symbol area (symbol area size bytes)
//! ```
//!
//! Offsets inside the symbol area are relative to its start. It begins with
//! a 20-byte header: the offset of the GIH, the offset and length of the
//! string table, and `ver6.00\0`. The GIH ("global info header") is a
//! presence mask (bit 0 FUNC, 1 TAGS, 2 TDEFS, 3 STATS, 4 EXTS, 5 PPS), the
//! number of functions if bit 0 is set, and a `u32` offset of each other
//! list whose bit is set. The function map follows it: one 7-byte FMAP per
//! function (`u8` last line less first line, `u32` offset of the FUNC, `u16`
//! first line).
//!
//! A FUNC is 26 bytes: `u16` mask of what follows it (0x08 parameters, 0x80
//! locals), `u16` name at 4 (an offset into the strings), `u32` code offset
//! at 10, `u16` `afstrt` at 16 (bytes of stack below the return address:
//! locals and saved registers together), and at 22 a `u16` mask of the
//! registers saved (bit n = D0-D7, A0-A7 as 0-15). Its parameters then its
//! locals follow as IDs, each chain ending at the first ID without the "next"
//! flag.
//!
//! An ID is 13 bytes, plus 4 if it names a structure or a typedef, plus a
//! chain of CTX records if it has more than one level of pointer or array:
//! `u8` flags (0x02 next, 0x04 structure: the offset of its TAG follows the
//! name; 0x08 "aggrn": a typedef of the TAG that follows it; 0x10 pointer;
//! 0x20 context: CTX records follow; 0x40 typedef: the offset of the
//! typedef's ID follows the name), `u16`, `u16` name, `u32` attr (low byte
//! the type, bit 0x20 of the top byte "in a register"), `i32` where: a
//! register number, or an offset from the stack pointer *as it was on entry*
//! (where the return address is): -4 is the first longword below it, +4 the
//! first parameter on the stack. SAS/C has no frame pointer for these.
//!
//! The declarator is the list of the pointer and array levels from the
//! outside in: `char *a[3]` is array, pointer; `char (*pa)[3]` is pointer,
//! array; `int m[2][3]` is array, array. If the outermost level is a
//! pointer it is the 0x10 flag, and the other levels are CTX records, one
//! byte each, or five for an array: a `u8` of kind (0x02 pointer, 0x04
//! array) plus 0x08 if another CTX follows, and for an array a `u32` length
//! (0xFFFFFFFF if unspecified).
//!
//! The STATS and EXTS lists that the GIH locates are chains of IDs, like a
//! function's: the file-scope `static` variables, and the global ones (those
//! the module defines and those it only declares `extern`). An ID's attr
//! tells them apart by its top byte: 0x01 defined here, 0x02 declared only,
//! 0x10 external linkage, 0x80 in BSS (else in the data hunk). The ID's last
//! field is the variable's offset in the module's data or BSS, not a stack
//! offset. After linking the module's data and BSS may sit anywhere in the
//! executable's hunks, and these offsets stay relative to them: the base
//! comes from the `HUNK_SYMBOL` of an exported variable (the symbol's value
//! less the variable's offset).
//!
//! A TAG is an ID-shaped record (`u8` flags, `u16`, `u16` name, `u32` attr,
//! `u32` *size*) for a structure, followed, if bit 0x10 of its flags is set,
//! by its members. A MEM is `u8` flags (0x01 structure: a `u32` TAG offset
//! follows the name; 0x04 pointer; 0x10 next), `u16`, `u16` name, `[u32]`,
//! `u32` attr (the type, as in an ID), `u32` byte offset in the structure.
//!
//! The frame, from the entry stack pointer down: the return address, the
//! stack locals, then the registers the function saves (lowest register at
//! the lowest address). Callers push arguments before a call and pop them
//! after, so the stack pointer at the call is lower than at the caller's own
//! frame.

use std::collections::HashMap;

/// How a basic type is encoded, as DWARF's `DW_ATE_*` has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    SignedChar,
    UnsignedChar,
    Signed,
    Unsigned,
    Float,
}

/// A basic type's name, size in bytes and encoding, from an attr's low
/// byte (0x08 is added for unsigned).
pub fn base_type(code: u8) -> Option<(&'static str, u8, Encoding)> {
    Some(match code {
        0x00 => ("char", 1, Encoding::SignedChar),
        0x08 => ("unsigned char", 1, Encoding::UnsignedChar),
        0x81 => ("short", 2, Encoding::Signed),
        0x89 => ("unsigned short", 2, Encoding::Unsigned),
        0x02 => ("int", 4, Encoding::Signed),
        0x0A => ("unsigned int", 4, Encoding::Unsigned),
        0x82 => ("long", 4, Encoding::Signed),
        0x8A => ("unsigned long", 4, Encoding::Unsigned),
        0x04 => ("float", 4, Encoding::Float),
        0x05 => ("double", 8, Encoding::Float),
        _ => return None,
    })
}

/// A type of a variable or member.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    /// A basic type, by the attr's code: see [`base_type`].
    Base(u8),
    Pointer(Box<Type>),
    /// An array of the type; the length is `None` if unspecified.
    Array(Box<Type>, Option<u32>),
    /// The structure whose TAG is at this offset in the symbol area:
    /// [`Types::structure`] resolves it.
    Struct(u32),
    /// The typedef whose ID is at this offset: [`Types::typedef`].
    Typedef(u32),
}

/// A structure: its name, size in bytes and members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Struct {
    pub name: String,
    pub size: u32,
    pub members: Vec<Member>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub ty: Type,
    pub offset: u32,
}

/// Where a variable lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// A register: D0-D7 are 0-7, A0-A7 are 8-15.
    Register(u8),
    /// An offset from the stack pointer as it was on entry to the function.
    Stack(i32),
}

/// A parameter or local.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Var {
    pub name: String,
    pub ty: Type,
    pub location: Location,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    /// In the module's code.
    pub offset: u32,
    pub first_line: u32,
    pub last_line: u32,
    pub params: Vec<Var>,
    pub autos: Vec<Var>,
    /// `afstrt`: bytes of stack below the return address.
    pub frame: u16,
    /// The numbers of the registers it saves, ascending.
    pub saved: Vec<u8>,
    /// Where the next function starts, or the end of the module's code.
    pub end: u32,
}

/// A variable at file scope that this module defines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Global {
    pub name: String,
    pub ty: Type,
    /// Whether `offset` is in the module's BSS, not its data.
    pub bss: bool,
    /// In the module's data or BSS, not the hunk.
    pub offset: u32,
    /// Internal linkage: no `HUNK_SYMBOL` names it.
    pub is_static: bool,
}

#[derive(Debug, Clone)]
pub struct Module {
    /// Of this module's code in the hunk, after linking.
    pub base: u32,
    pub code_size: u32,
    pub source: String,
    /// Ascending by offset.
    pub functions: Vec<Function>,
    pub globals: Vec<Global>,
    pub types: Types,
}

/// A record of a kind this doesn't know how to read, or one cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported;

type Result<T> = std::result::Result<T, Unsupported>;

const ID_NEXT: u8 = 0x02;
const ID_AGGR: u8 = 0x04;
const ID_AGGRN: u8 = 0x08;
const ID_POINTER: u8 = 0x10;
const ID_CONTEXT: u8 = 0x20;
const ID_TDEF: u8 = 0x40;
const ID_KNOWN: u8 = ID_NEXT | ID_AGGR | ID_AGGRN | ID_POINTER | ID_CONTEXT | ID_TDEF;
const MEM_AGGR: u8 = 0x01;
const MEM_POINTER: u8 = 0x04;
const MEM_NEXT: u8 = 0x10;
const TAG_MEMBERS: u8 = 0x10;
const CTX_POINTER: u8 = 0x02;
const CTX_ARRAY: u8 = 0x04;
const CTX_NEXT: u8 = 0x08;
/// The most pointer and array levels one declarator may have.
const MAX_LEVELS: usize = 32;
/// The bits of a CTX byte that say what kind of level it is.
const CTX_KIND: u8 = CTX_POINTER | CTX_ARRAY;
const FUNC_PARMS: u16 = 0x08;
const FUNC_AUTOS: u16 = 0x80;
const FUNC_SIZE: usize = 26;
const FMAP_SIZE: usize = 7;
const ID_SIZE: usize = 13;
/// In the attr's top byte.
const ATTR_IN_REGISTER: u8 = 0x20;

fn u16_at(b: &[u8], at: usize) -> Result<u16> {
    let end = at.checked_add(2).ok_or(Unsupported)?;
    let s = b.get(at..end).ok_or(Unsupported)?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    let end = at.checked_add(4).ok_or(Unsupported)?;
    let s = b.get(at..end).ok_or(Unsupported)?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn string_at(table: &[u8], offset: usize) -> String {
    let rest = table.get(offset..).unwrap_or(&[]);
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    rest[..end].iter().map(|&b| char::from(b)).collect()
}

/// What `Types::read` reads: which kind of record is at an offset.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Record {
    Id,
    Member,
    /// A TAG's flags mean something else: no extra word, no CTX.
    Tag,
}

/// One ID, TAG or MEM record.
struct Raw {
    flags: u8,
    name: String,
    /// The `u32` after the name, if the flags say there is one.
    extra: Option<u32>,
    attr: u32,
    /// The last field: where, a member's offset, or a TAG's size.
    last: i32,
    /// The record's size, including the CTX records that follow it.
    length: usize,
    /// The levels the CTX records give, outermost first.
    levels: Vec<Level>,
}

/// A level of pointer or array in a declarator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Pointer,
    /// An array; the length is `None` if unspecified.
    Array(Option<u32>),
}

/// The structures and typedefs of one module, read from the symbol area as
/// the variables that use them are decoded: [`Types::check`] makes sure
/// everything a type refers to can be resolved, and fills the caches that
/// [`Types::structure`] and [`Types::typedef`] answer from.
#[derive(Debug, Clone)]
pub struct Types {
    area: Vec<u8>,
    strings: Vec<u8>,
    structs: HashMap<u32, Struct>,
    typedefs: HashMap<u32, (String, Type)>,
}

impl Types {
    fn new(area: Vec<u8>, strings: Vec<u8>) -> Self {
        Types {
            area,
            strings,
            structs: HashMap::new(),
            typedefs: HashMap::new(),
        }
    }

    /// The structure at `offset`, which [`Types::check`] has resolved: all
    /// that a [`Type`] of a decoded variable refers to has been.
    pub fn structure(&self, offset: u32) -> Option<&Struct> {
        self.structs.get(&offset)
    }

    /// The typedef at `offset`: its name and the type it stands for.
    pub fn typedef(&self, offset: u32) -> Option<(&str, &Type)> {
        self.typedefs
            .get(&offset)
            .map(|(name, ty)| (name.as_str(), ty))
    }

    fn read(&self, at: usize, kind: Record) -> Result<Raw> {
        let area = &self.area;
        if at.checked_add(ID_SIZE).ok_or(Unsupported)? > area.len() {
            return Err(Unsupported);
        }
        let flags = area[at];
        let extra_flag = match kind {
            Record::Tag => 0,
            Record::Member => MEM_AGGR,
            Record::Id => ID_AGGR | ID_TDEF,
        };
        match kind {
            Record::Tag => {}
            Record::Member if flags & !(MEM_AGGR | MEM_POINTER | MEM_NEXT) != 0 => {
                return Err(Unsupported);
            }
            Record::Id if flags & !ID_KNOWN != 0 => return Err(Unsupported),
            _ => {}
        }
        let name = string_at(&self.strings, usize::from(u16_at(area, at + 3)?));
        let mut p = at + 5;
        let mut extra = None;
        if flags & extra_flag != 0 {
            extra = Some(u32_at(area, p)?);
            p += 4;
        }
        let attr = u32_at(area, p)?;
        let last = u32_at(area, p + 4)? as i32;
        p += 8;
        let mut levels = Vec::new();
        if kind == Record::Id && flags & ID_CONTEXT != 0 {
            loop {
                // No real declarator is this deep: a damaged block's chain of
                // levels would otherwise nest as many types.
                if levels.len() >= MAX_LEVELS {
                    return Err(Unsupported);
                }
                let byte = *area.get(p).ok_or(Unsupported)?;
                p += 1;
                match byte & CTX_KIND {
                    CTX_POINTER => levels.push(Level::Pointer),
                    CTX_ARRAY => {
                        let length = u32_at(area, p)?;
                        p += 4;
                        levels.push(Level::Array((length != 0xFFFF_FFFF).then_some(length)));
                    }
                    _ => return Err(Unsupported),
                }
                if byte & CTX_NEXT == 0 {
                    break;
                }
            }
        }
        Ok(Raw {
            flags,
            name,
            extra,
            attr,
            last,
            length: p - at,
            levels,
        })
    }

    /// The type an ID or MEM record describes. `following` is where a
    /// typedef of "the structure right after it" finds it.
    fn type_of(&self, raw: &Raw, kind: Record, following: u32) -> Result<Type> {
        let member = kind == Record::Member;
        let (aggr, pointer) = if member {
            (MEM_AGGR, MEM_POINTER)
        } else {
            (ID_AGGR, ID_POINTER)
        };
        let flags = raw.flags;
        let mut ty = if !member && flags & ID_TDEF != 0 {
            Type::Typedef(raw.extra.ok_or(Unsupported)?)
        } else if flags & aggr != 0 {
            Type::Struct(raw.extra.ok_or(Unsupported)?)
        } else if !member && flags & ID_AGGRN != 0 {
            Type::Struct(following)
        } else {
            Type::Base(
                base_type(raw.attr as u8)
                    .map(|_| raw.attr as u8)
                    .ok_or(Unsupported)?,
            )
        };
        // The levels from the outside in: the pointer flag, then the CTX
        // records. They apply to the base type from the last to the first.
        let outer = (flags & pointer != 0).then_some(Level::Pointer);
        for level in outer.iter().chain(&raw.levels).rev() {
            ty = match *level {
                Level::Pointer => Type::Pointer(Box::new(ty)),
                Level::Array(length) => Type::Array(Box::new(ty), length),
            };
        }
        Ok(ty)
    }

    /// The variable at `at`: its raw record, type and the record's length.
    fn variable(&mut self, at: usize) -> Result<(Raw, Type)> {
        let raw = self.read(at, Record::Id)?;
        let ty = self.type_of(&raw, Record::Id, (at + raw.length) as u32)?;
        self.check(&ty, &mut Vec::new())?;
        Ok((raw, ty))
    }

    fn resolve_typedef(&mut self, offset: u32) -> Result<()> {
        if self.typedefs.contains_key(&offset) {
            return Ok(());
        }
        let raw = self.read(offset as usize, Record::Id)?;
        let ty = self.type_of(&raw, Record::Id, offset + raw.length as u32)?;
        self.typedefs.insert(offset, (raw.name, ty));
        Ok(())
    }

    fn resolve_struct(&mut self, offset: u32) -> Result<()> {
        if self.structs.contains_key(&offset) {
            return Ok(());
        }
        let tag = self.read(offset as usize, Record::Tag)?;
        let mut members = Vec::new();
        let mut at = offset as usize + tag.length;
        if tag.flags & TAG_MEMBERS != 0 {
            loop {
                let m = self.read(at, Record::Member)?;
                let ty = self.type_of(&m, Record::Member, 0)?;
                members.push(Member {
                    name: m.name,
                    ty,
                    offset: m.last as u32,
                });
                at += m.length;
                if m.flags & MEM_NEXT == 0 {
                    break;
                }
            }
        }
        self.structs.insert(
            offset,
            Struct {
                name: tag.name,
                size: tag.last as u32,
                members,
            },
        );
        Ok(())
    }

    /// Resolves `ty` and everything it refers to, or fails if any of it can't
    /// be decoded. `seen` stops at a structure already being checked, as
    /// structures can contain pointers to themselves.
    fn check(&mut self, ty: &Type, seen: &mut Vec<Type>) -> Result<()> {
        match ty {
            Type::Base(_) => Ok(()),
            Type::Pointer(inner) | Type::Array(inner, _) => self.check(inner, seen),
            Type::Struct(offset) | Type::Typedef(offset) => {
                if seen.contains(ty) {
                    return Ok(());
                }
                seen.push(ty.clone());
                if matches!(ty, Type::Struct(_)) {
                    self.resolve_struct(*offset)?;
                    let members: Vec<Type> = self.structs[offset]
                        .members
                        .iter()
                        .map(|m| m.ty.clone())
                        .collect();
                    members.iter().try_for_each(|m| self.check(m, seen))
                } else {
                    self.resolve_typedef(*offset)?;
                    let inner = self.typedefs[offset].1.clone();
                    self.check(&inner, seen)
                }
            }
        }
    }
}

/// The chain of IDs from `at`, ending at the first without the next flag:
/// the variables that can be decoded, and the offset after the chain, or
/// `None` if it can't be followed to its end (a record of a kind whose
/// length isn't known): what follows it is lost too. A variable whose type
/// can't be described is left out.
fn read_ids(types: &mut Types, at: usize) -> (Vec<Var>, Option<usize>) {
    let mut out = Vec::new();
    let mut at = at;
    loop {
        match types.variable(at) {
            Ok((raw, ty)) => {
                at += raw.length;
                let top = (raw.attr >> 24) as u8;
                // A register number outside D0-A7 is not a register: leave
                // the variable out.
                let location = if top & ATTR_IN_REGISTER != 0 {
                    u8::try_from(raw.last)
                        .ok()
                        .filter(|&r| r < 16)
                        .map(Location::Register)
                } else {
                    Some(Location::Stack(raw.last))
                };
                if let Some(location) = location {
                    out.push(Var {
                        name: raw.name,
                        ty,
                        location,
                    });
                }
                if raw.flags & ID_NEXT == 0 {
                    return (out, Some(at));
                }
            }
            Err(Unsupported) => {
                // Is it at least a record whose length is known? Then skip
                // it and go on; otherwise the rest of the chain is lost.
                let Ok(raw) = types.read(at, Record::Id) else {
                    return (out, None);
                };
                at += raw.length;
                if raw.flags & ID_NEXT == 0 {
                    return (out, Some(at));
                }
            }
        }
    }
}

/// Bits of the top byte of a global's attr.
const ATTR_DEFINED: u8 = 0x01;
const ATTR_BSS: u8 = 0x80;
/// The GIH's presence bits, which are also the order of its lists.
const GIH_TAGS: u8 = 0x02;
const GIH_TDEFS: u8 = 0x04;
const GIH_STATS: u8 = 0x08;
const GIH_EXTS: u8 = 0x10;
const GIH_PPS: u8 = 0x20;

/// The file-scope variables that the chain of IDs at `at` defines, those it
/// can decode: a declaration without a definition is not one.
fn read_globals(types: &mut Types, at: usize, is_static: bool) -> Vec<Global> {
    let mut out = Vec::new();
    let mut at = at;
    loop {
        let (flags, length) = match types.variable(at) {
            Ok((raw, ty)) => {
                let top = (raw.attr >> 24) as u8;
                if top & ATTR_DEFINED != 0 {
                    out.push(Global {
                        name: raw.name,
                        ty,
                        bss: top & ATTR_BSS != 0,
                        offset: raw.last as u32,
                        is_static,
                    });
                }
                (raw.flags, raw.length)
            }
            // A variable of a type that can't be decoded: skip it if its
            // length is known, else the rest of the chain is lost.
            Err(Unsupported) => match types.read(at, Record::Id) {
                Ok(raw) => (raw.flags, raw.length),
                Err(Unsupported) => return out,
            },
        };
        at += length;
        if flags & ID_NEXT == 0 {
            return out;
        }
    }
}

/// Whether `payload` is a `SRC6` block (from its base offset word).
pub fn is_src6(payload: &[u8]) -> bool {
    payload.get(4..8) == Some(b"SRC6")
}

/// The [`Module`] in a `SRC6` block's payload, or `None` if it is not one,
/// is not the version this understands, or is cut short.
pub fn parse(payload: &[u8]) -> Option<Module> {
    parse_inner(payload).ok().flatten()
}

fn parse_inner(payload: &[u8]) -> Result<Option<Module>> {
    if payload.len() < 20 || !is_src6(payload) {
        return Ok(None);
    }
    let base = u32_at(payload, 0)?;
    let code_size = u32_at(payload, 8)?;
    let sym_size = u32_at(payload, 12)? as usize;
    let name_len = u32_at(payload, 16)? as usize;
    let area_at = 20usize.checked_add(name_len).ok_or(Unsupported)?;
    let area_end = area_at.checked_add(sym_size).ok_or(Unsupported)?;
    let Some(area) = payload.get(area_at..area_end) else {
        return Ok(None);
    };
    if sym_size < 20 || &area[12..19] != b"ver6.00" {
        return Ok(None);
    }
    let name_bytes = payload.get(20..20 + name_len).ok_or(Unsupported)?;
    let source: String = name_bytes
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| char::from(b))
        .collect();
    let gih = u32_at(area, 0)? as usize;
    let strtab = u32_at(area, 4)? as usize;
    let strlen = u32_at(area, 8)? as usize;
    let strings = area
        .get(strtab..strtab.checked_add(strlen).ok_or(Unsupported)?)
        .ok_or(Unsupported)?
        .to_vec();

    let mask = *area.get(gih).ok_or(Unsupported)?;
    let mut at = gih + 1;
    let mut count = 0;
    if mask & 0x01 != 0 {
        count = usize::from(u16_at(area, at)?);
        at += 2;
    }
    // The offsets of the other lists follow, in bit order.
    let mut lists = HashMap::new();
    for bit in [GIH_TAGS, GIH_TDEFS, GIH_STATS, GIH_EXTS, GIH_PPS] {
        if mask & bit != 0 {
            lists.insert(bit, u32_at(area, at)? as usize);
            at += 4;
        }
    }

    let mut types = Types::new(area.to_vec(), strings.clone());
    let mut functions = Vec::new();
    for i in 0..count {
        let fmap = at + FMAP_SIZE * i;
        let span = *area.get(fmap).ok_or(Unsupported)?;
        let off = u32_at(area, fmap + 1)? as usize;
        let first = u16_at(area, fmap + 5)?;
        let func = area.get(off..off + FUNC_SIZE).ok_or(Unsupported)?;
        let has = u16_at(func, 0)?;
        let mut cursor = Some(off + FUNC_SIZE);
        let mut params = Vec::new();
        let mut autos = Vec::new();
        if let (true, Some(c)) = (has & FUNC_PARMS != 0, cursor) {
            (params, cursor) = read_ids(&mut types, c);
        }
        if let (true, Some(c)) = (has & FUNC_AUTOS != 0, cursor) {
            (autos, _) = read_ids(&mut types, c);
        }
        let saved_mask = u16_at(func, 22)?;
        functions.push(Function {
            name: string_at(&strings, usize::from(u16_at(func, 4)?)),
            offset: u32_at(func, 10)?,
            first_line: u32::from(first),
            last_line: u32::from(first) + u32::from(span),
            params,
            autos,
            frame: u16_at(func, 16)?,
            saved: (0..16u8).filter(|r| saved_mask & (1 << r) != 0).collect(),
            end: 0,
        });
    }
    functions.sort_by_key(|f| f.offset);
    let starts: Vec<u32> = functions.iter().map(|f| f.offset).collect();
    for (i, f) in functions.iter_mut().enumerate() {
        f.end = starts.get(i + 1).copied().unwrap_or(code_size);
    }
    let mut globals = Vec::new();
    for (bit, is_static) in [(GIH_STATS, true), (GIH_EXTS, false)] {
        if let Some(&list) = lists.get(&bit) {
            globals.extend(read_globals(&mut types, list, is_static));
        }
    }
    Ok(Some(Module {
        base,
        code_size,
        source,
        functions,
        globals,
        types,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sasc_testdata as data;

    fn type_name(t: &Type, types: &Types) -> String {
        match t {
            Type::Base(code) => base_type(*code).unwrap().0.to_string(),
            Type::Pointer(inner) => format!("{}*", type_name(inner, types)),
            Type::Array(inner, n) => format!("{}[{}]", type_name(inner, types), n.unwrap_or(0)),
            Type::Struct(o) => format!("struct {}", types.structure(*o).unwrap().name),
            Type::Typedef(o) => types.typedef(*o).unwrap().0.to_string(),
        }
    }

    fn describe(v: &Var, types: &Types) -> String {
        let at = match v.location {
            Location::Register(r) => format!("reg{r}"),
            Location::Stack(o) => format!("sp{o:+}"),
        };
        format!("{}:{}@{at}", v.name, type_name(&v.ty, types))
    }

    #[test]
    fn file_scope_variables_say_which_area_they_are_in_and_where() {
        let m = parse_hex(data::GLOB);
        let mut got: Vec<(String, String, bool, u32, bool)> = m
            .globals
            .iter()
            .map(|g| {
                (
                    g.name.clone(),
                    type_name(&g.ty, &m.types),
                    g.bss,
                    g.offset,
                    g.is_static,
                )
            })
            .collect();
        got.sort();
        let row = |n: &str, t: &str, bss, o, s| (n.to_string(), t.to_string(), bss, o, s);
        assert_eq!(
            got,
            [
                row("buf", "char[16]", true, 16, false),
                row("ext", "int", false, 8, false),
                row("g", "int", true, 0, false),
                row("gp", "struct pt", true, 8, false),
                row("init", "int", false, 0, false),
                row("sinit", "int", false, 4, true),
                row("stat_", "int", true, 4, true),
            ]
        );
    }

    #[test]
    fn a_declaration_without_a_definition_is_not_a_global_of_the_module() {
        // `extern int ext;` is declared, and defined elsewhere.
        let m = parse_hex(data::GLOBX);
        let mut names: Vec<&str> = m.globals.iter().map(|g| g.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["buf", "g", "gp", "init", "sinit", "stat_"]);
    }

    fn parse_hex(hex: &str) -> Module {
        parse(&data::bytes(hex)).expect("a SRC6 block")
    }

    fn all(vars: &[Var], types: &Types) -> Vec<String> {
        vars.iter().map(|v| describe(v, types)).collect()
    }

    #[test]
    fn the_smallest_program_has_one_function_and_no_variables() {
        let m = parse_hex(data::A);
        assert_eq!(
            (m.base, m.code_size, m.source.as_str()),
            (0, 12, "WORK:a.c")
        );
        let [main] = &m.functions[..] else {
            panic!("one function")
        };
        assert_eq!(
            (
                main.name.as_str(),
                main.offset,
                main.end,
                main.first_line,
                main.last_line
            ),
            ("main", 0, 12, 3, 4)
        );
        assert!(main.params.is_empty() && main.autos.is_empty());
    }

    #[test]
    fn a_static_function_is_named_and_its_extent_runs_to_the_next() {
        let m = parse_hex(data::D);
        let [two, main] = &m.functions[..] else {
            panic!("two functions")
        };
        assert_eq!((two.name.as_str(), two.offset, two.end), ("two", 0, 0x16));
        assert_eq!(
            (main.name.as_str(), main.offset, main.end),
            ("main", 0x16, 0x2C)
        );
        assert_eq!(all(&two.params, &m.types), ["n:int@reg7"]);
    }

    #[test]
    fn register_variables_say_which_register() {
        let m = parse_hex(data::G);
        assert_eq!(
            all(&m.functions[0].autos, &m.types),
            [
                "c:char@reg7",
                "s:short@reg6",
                "l:long@reg5",
                "p:char*@reg13"
            ]
        );
    }

    #[test]
    fn stack_variables_are_offsets_from_the_entry_sp_and_every_basic_type_decodes() {
        let m = parse_hex(data::T);
        assert_eq!(
            all(&m.functions[0].autos, &m.types),
            [
                "c1:char@sp-4",
                "c2:unsigned char@sp-56",
                "s1:short@sp-60",
                "s2:unsigned short@sp-64",
                "i1:int@sp-68",
                "i2:unsigned int@sp-8",
                "l1:long@sp-12",
                "l2:unsigned long@sp-16",
                "f1:float@sp-20",
                "d1:double@sp-28",
                "p1:int*@sp-32",
                "p2:char*@sp-36",
                "arr:int[4]@sp-52",
            ]
        );
    }

    #[test]
    fn structures_typedefs_pointers_and_arrays_decode() {
        let m = parse_hex(data::AGG);
        let main = &m.functions[0];
        assert_eq!(
            all(&main.autos, &m.types),
            [
                "p:struct pt@sp-8",
                "q:PT@sp-16",
                "m:myint@sp-20",
                "arr:int[3]@sp-32",
                "name:char[8]@sp-40",
                "pp:struct pt*@reg13",
            ]
        );
        let int = Type::Base(0x02);
        let pt = m.types.structure(45).unwrap();
        assert_eq!((pt.name.as_str(), pt.size), ("pt", 8));
        assert_eq!(
            pt.members,
            [
                Member {
                    name: "x".into(),
                    ty: int.clone(),
                    offset: 0
                },
                Member {
                    name: "y".into(),
                    ty: int.clone(),
                    offset: 4
                },
            ]
        );
        assert_eq!(
            m.types.typedef(32),
            Some(("PT", &Type::Struct(45))),
            "a typedef of the structure right after it"
        );
        assert_eq!(m.types.typedef(84), Some(("myint", &int)));
        assert_eq!(main.frame, 44);
    }

    #[test]
    fn a_self_referential_structure_and_the_stdio_typedefs_decode() {
        let m = parse_hex(data::DBG);
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["triple", "main"]);
        let [triple, _] = &m.functions[..] else {
            panic!()
        };
        assert_eq!(all(&triple.params, &m.types), ["n:int@reg7"]);
    }

    #[test]
    fn frame_size_and_saved_registers_come_from_the_function_record() {
        let m = parse_hex(data::G);
        assert_eq!(
            (m.functions[0].frame, m.functions[0].saved.clone()),
            (16, vec![5, 6, 7, 13])
        );
        let m = parse_hex(data::D);
        let [two, main] = &m.functions[..] else {
            panic!()
        };
        assert_eq!(
            (two.frame, two.saved.clone(), main.frame, main.saved.clone()),
            (4, vec![7], 0, vec![])
        );
        let m = parse_hex(data::T);
        assert_eq!(
            (m.functions[0].frame, m.functions[0].saved.clone()),
            (68, vec![])
        );
    }

    #[test]
    fn an_id_of_a_kind_with_a_longer_record_ends_the_chain_and_what_follows() {
        let mut mangled = data::bytes(data::D);
        let id_at = 20 + 8 + 58; // `two`'s parameter `n`: past the 8-byte name and 58 into the area
        assert_eq!(mangled[id_at], 0);
        mangled[id_at] |= 0x40; // a flag this doesn't know
        let m = parse(&mangled).unwrap();
        let [two, main] = &m.functions[..] else {
            panic!()
        };
        assert!(
            two.params.is_empty() && two.autos.is_empty(),
            "left out, not decoded as something else"
        );
        assert_eq!(main.name, "main", "the other function is still found");
    }

    #[test]
    fn something_that_is_not_a_version_6_block_is_not_decoded() {
        assert!(parse(&[0, 0, 0, 0, b'L', b'I', b'N', b'E']).is_none());
        let mut mangled = data::bytes(data::A);
        let at = mangled.windows(7).position(|w| w == b"ver6.00").unwrap();
        mangled[at] = b'x';
        assert!(parse(&mangled).is_none());
        assert!(
            parse(&data::bytes(data::A)[..30]).is_none(),
            "a truncated block"
        );
    }

    /// An ID with the context flag followed by `ctx` bytes, in a symbol area.
    fn id_with_ctx(ctx: &[u8]) -> Types {
        let mut area = vec![ID_CONTEXT, 0, 0, 0, 0]; // flags, u16, name at 0
        area.extend([0, 0, 0, 0x02]); // attr: int
        area.extend(0u32.to_be_bytes()); // where
        area.extend(ctx);
        Types::new(area, b"x\0".to_vec())
    }

    #[test]
    fn a_chain_of_levels_is_followed_but_not_without_limit() {
        // Three pointer levels: two with "next", then the last.
        let types = id_with_ctx(&[0x0A, 0x0A, 0x02]);
        let raw = types.read(0, Record::Id).unwrap();
        assert_eq!(raw.levels, [Level::Pointer; 3]);
        assert_eq!(raw.length, 13 + 3);
        // A block that goes on and on is not decoded, so as not to build a type that deep.
        let mut long = vec![0x0A; 100];
        long.push(0x02);
        assert!(id_with_ctx(&long).read(0, Record::Id).is_err());
        // A chain that says "next" and then ends is cut short, not read past.
        assert!(id_with_ctx(&[0x0A]).read(0, Record::Id).is_err());
    }
}
