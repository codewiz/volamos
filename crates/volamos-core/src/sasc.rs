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
//! function's parameters, locals and `static`s: name, where it lives, and
//! its type. A type is made of the basic types and `void`; pointers, arrays
//! and functions to any depth; structures, unions (members, with bit-fields)
//! and enumerations (their enumerators); and typedefs of these, which may be
//! members of each other. The file-scope variables this module defines are
//! decoded too, with where in its data or BSS they are. Not decoded: the
//! parameters of a function type, which SAS/C does not record. A variable of
//! a type this can't describe is left out, and so is a chain of variables
//! that stops at a record of a kind whose length is not known.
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
//! list whose bit is set. The function map follows it: one FMAP per function,
//! 7 bytes, or 11 if the function has blocks: a `u8` (bit 0x80: it has blocks,
//! and the rest is last line less first line), the `u32` offset of the FUNC,
//! the `u32` offset of its last BLK if it has blocks, and the `u16` first
//! line.
//!
//! A FUNC is 26 bytes: `u16` mask of what follows it (0x08 parameters, 0x10
//! TAGs, 0x20 typedefs, 0x40 `static`s, 0x80 locals), `u16` name at 4 (an offset into the strings), `u32` code offset
//! at 10, `u16` `afstrt` at 16 (bytes of stack below the return address:
//! locals and saved registers together), and at 22 a `u16` mask of the
//! registers saved (bit n = D0-D7, A0-A7 as 0-15), and a `u16` of FP
//! registers saved at 24 (bit n = FPn, 12 bytes each, in `afstrt`). The attr
//! at 6 has the return type in its low byte (`void` 0x07, `double` 0x05), and
//! flags above it for the calling convention. Its parameters, then its TAGs
//! (with their members), typedefs, `static`s and locals follow, in that order,
//! each chain ending at the first record without the "next" flag. A
//! function's own TAGs and typedefs are only skipped: what uses them refers
//! to them by offset. The `static`s are like file-scope variables,
//! with a data or BSS offset in place of the stack offset; names starting
//! `?` are the compiler's templates for initialised aggregates, and not
//! variables.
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
//! byte each, or five for an array: a `u8` of kind (0x01 function returning
//! the type, 0x02 pointer, 0x04 array) plus 0x08 if another CTX follows, and
//! for an array a `u32` length (0xFFFFFFFF if unspecified). The attr's low
//! byte is what the whole declarator is made of; 0x07 is `void`.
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
//! `u32` *size*). Its attr says what it is: the top byte has 0x10 for a
//! structure or a union (the low bit of the attr is set for a union), and not
//! for an enumeration. A structure or union is followed, if bit 0x10 of its
//! flags is set, by its members; an enumeration by its enumerators, as IDs
//! whose last field is the value.
//!
//! A member whose type is a structure, union or enumeration with no tag
//! (`struct { int x; } pt;`, `union { long l; short w; } v;`) has the flag
//! 0x02 ("aggrn", the member's twin of an ID's 0x08): its type is the TAG
//! that follows the member, and its CTX records if it has any, *inside the
//! chain of members* and not after it. That TAG has no name and is followed by
//! its own members (which may nest the same way), and then the parent's next
//! member, if the member has the "next" flag. A chain of TAGs has, besides
//! TAGs (flags with 0x08 set), 5-byte `SymbolicTag` records (`u8` flags, 0x04
//! and 0x02 for "next", then a `u32`: the offset of an anonymous TAG): one for
//! each tag nested in another's members, listed after the TAG that has them.
//! They are not needed to find a type.
//!
//! A BLK (a block with variables of its own) is a `u8` of flags (0x10 it has
//! variables, 0x20 a link to the block before it, 0x40 a link to the last
//! block inside it), a `u16`, the `u16` offset of its variables (a chain of
//! IDs), the `u32` link to the last block inside, if 0x40, the `u32` link to
//! the block before, if 0x20 (in that order), and the `u16` first and last
//! lines. The FMAP gives a function's last block, and the others are found
//! through the links, last to first.
//!
//! A MEM is like an ID with other flag bits: 0x01 structure, union or
//! enumeration (a `u32` TAG offset follows the name), 0x04 pointer, 0x08
//! context (CTX records follow), 0x10 next, 0x20 typedef (a `u32` offset
//! follows the name), 0x40 bit-field. Then `u16`, `u16` name, `[u32]`,
//! `u32` attr (the type, as in an ID), `u32` byte offset in the structure.
//!
//! A bit-field MEM is two bytes longer. Its last word is the bit offset (a
//! `u8`), the width (a `u8`) and a `u16`, and a `u16` follows it, the byte
//! offset that the bit offset counts from. Bits are numbered from the most
//! significant bit of that byte, and a field can run past the end of its
//! type. The attr gives the size class of the unit (its low three bits: 0, 1
//! and 2 for 1, 2 and 4 bytes), 0x08 unsigned and 0x40 signed; a plain `int`
//! bit-field is unsigned in SAS/C.
//!
//! The frame, from the entry stack pointer down: the return address, the
//! stack locals, then the registers the function saves (lowest register at
//! the lowest address). Callers push arguments before a call and pop them
//! after, so the stack pointer at the call is lower than at the caller's own
//! frame.

use std::collections::{HashMap, HashSet};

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
    /// `void`: only behind a pointer, or as what a function returns.
    Void,
    Pointer(Box<Type>),
    /// An array of the type; the length is `None` if unspecified.
    Array(Box<Type>, Option<u32>),
    /// A function that returns the type. SAS/C's debug information says
    /// nothing about its parameters.
    Function(Box<Type>),
    /// The structure, union or enumeration whose TAG is at this offset in
    /// the symbol area: [`Types::tagged`] resolves it.
    Tagged(u32),
    /// The typedef whose ID is at this offset: [`Types::typedef`].
    Typedef(u32),
}

/// What a TAG declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Struct,
    Union,
    Enum,
}

/// A structure, a union or an enumeration: its name (empty if it has none),
/// size in bytes, and its members or enumerators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tagged {
    pub kind: Kind,
    pub name: String,
    pub size: u32,
    /// Of a structure or a union.
    pub members: Vec<Member>,
    /// Of an enumeration: each name and value.
    pub enumerators: Vec<(String, i32)>,
    /// Declared and not defined (`struct node;`): it has no members, and no size.
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub ty: Type,
    /// In bytes from the start of the structure; of a bit-field, of the
    /// storage unit it is counted from.
    pub offset: u32,
    /// For a bit-field.
    pub bits: Option<Bits>,
}

/// A bit-field's place. The bits are counted from the most significant bit
/// of the byte at the member's offset, and a field may run on past the end
/// of the type it is declared as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bits {
    /// From that bit to the field's first (most significant) bit.
    pub offset: u32,
    pub size: u32,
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
    /// The blocks in it (`{ ... }` with variables of their own), in order.
    pub blocks: Vec<Block>,
    /// The `static` variables declared in the function: like file-scope
    /// ones, but only in scope in it.
    pub statics: Vec<Global>,
    /// `afstrt`: bytes of stack below the return address.
    pub frame: u16,
    /// The numbers of the registers it saves, ascending.
    pub saved: Vec<u8>,
    /// Where the next function starts, or the end of the module's code.
    pub end: u32,
}

/// A block in a function: a scope of its own for variables, between two of the
/// source's lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub first_line: u32,
    pub last_line: u32,
    pub autos: Vec<Var>,
    /// The blocks inside it, in order.
    pub blocks: Vec<Block>,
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

/// The bits of an ID's flags, and of a MEM's, which are not the same ones.
struct Flags {
    aggr: u8,
    pointer: u8,
    context: u8,
    typedef: u8,
    next: u8,
}

const ID_FLAGS: Flags = Flags {
    aggr: 0x04,
    pointer: 0x10,
    context: 0x20,
    typedef: 0x40,
    next: 0x02,
};
const MEM_FLAGS: Flags = Flags {
    aggr: 0x01,
    pointer: 0x04,
    context: 0x08,
    typedef: 0x20,
    next: 0x10,
};
/// An ID's: a typedef of the TAG that follows it.
const ID_AGGRN: u8 = 0x08;
/// A MEM's: a bit-field.
const MEM_BITFIELD: u8 = 0x40;
/// A MEM's: its type is the tagless TAG that follows it.
const MEM_AGGRN: u8 = 0x02;
/// A record in a chain of TAGs that is only a pointer to a tag nested in
/// another's members (and has not the `TAG_PRESENT` bit a TAG has).
const TAG_SYMBOLIC: u8 = 0x04;
const TAG_PRESENT: u8 = 0x08;
/// A TAG's, and a `SymbolicTag`'s, "another follows in the chain".
const TAG_NEXT: u8 = 0x02;
/// The length of a `SymbolicTag` record.
const SYMBOLIC_SIZE: usize = 5;
/// The most tags one inside another: no real declaration is this deep, and a
/// damaged block that nests as deep as it has bytes would otherwise recurse as
/// far.
const MAX_NESTING: usize = 16;
const ID_NEXT: u8 = ID_FLAGS.next;
const TAG_MEMBERS: u8 = 0x10;
const CTX_FUNCTION: u8 = 0x01;
const CTX_POINTER: u8 = 0x02;
const CTX_ARRAY: u8 = 0x04;
const CTX_NEXT: u8 = 0x08;
/// The most pointer and array levels one declarator may have.
const MAX_LEVELS: usize = 32;
/// The bits of a CTX byte that say what kind of level it is.
const CTX_KIND: u8 = CTX_FUNCTION | CTX_POINTER | CTX_ARRAY;
/// The attr's low byte for `void`.
const VOID_CODE: u8 = 0x07;
/// A TAG's attr has this in its top byte if it is a structure or a union;
/// an enumeration has not.
const TAG_AGGREGATE: u32 = 0x10;
/// Whether a TAG's attr is of a structure or a union and not an enumeration.
fn is_aggregate(attr: u32, size: i32) -> bool {
    (attr >> 24) & TAG_AGGREGATE != 0 || (is_incomplete(attr, size) && attr & 0xFF < 2)
}

/// Whether a TAG's attr says it is declared and not defined (`struct node;`,
/// then `struct node *p;`): 0x00500000 plus 0, 1 or 2 for a structure, a union
/// or an enumeration, and a size of 0. It has the members flag all the same, but
/// nothing follows it that is its members. A defined enumeration has 2 alone.
fn is_incomplete(attr: u32, size: i32) -> bool {
    (attr >> 16) & 0xFF == 0x50 && (attr >> 24) == 0 && attr & 0xFF < 3 && size == 0
}
/// In a bit-field's attr: signed, and unsigned. Neither is also unsigned:
/// SAS/C treats a plain `int` bit-field as unsigned.
const BITS_SIGNED: u32 = 0x40;
const FUNC_PARMS: u16 = 0x08;
const FUNC_TAGS: u16 = 0x10;
const FUNC_TDEFS: u16 = 0x20;
const FUNC_STATS: u16 = 0x40;
const FUNC_AUTOS: u16 = 0x80;
const FUNC_SIZE: usize = 26;
/// In an FMAP's first byte: the function has blocks, whose last one the FMAP
/// then gives, after the FUNC's offset. The rest of the byte is the number of
/// lines the function has, less one.
const FMAP_BLOCKS: u8 = 0x80;
/// A BLK's flags: variables, a link to the previous block at its level, and a
/// link to the last block inside it.
const BLK_AUTOS: u8 = 0x10;
const BLK_SLINK: u8 = 0x20;
const BLK_CLINK: u8 = 0x40;
const BLK_KNOWN: u8 = BLK_AUTOS | BLK_SLINK | BLK_CLINK;
/// How deep blocks nest, and how many a function may have in all, before a
/// damaged block's links are taken for a loop.
const MAX_BLOCK_DEPTH: usize = 32;
const MAX_BLOCKS: usize = 4096;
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

impl Record {
    fn flags(self) -> Option<&'static Flags> {
        match self {
            Record::Id => Some(&ID_FLAGS),
            Record::Member => Some(&MEM_FLAGS),
            Record::Tag => None,
        }
    }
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
    /// A bit-field's place: bit offset, width, and the byte offset it is
    /// counted from.
    bits: Option<(u32, u32, u32)>,
    /// The record's size, including the CTX records that follow it.
    length: usize,
    /// The levels the CTX records give, outermost first.
    levels: Vec<Level>,
}

/// A level of pointer, array or function in a declarator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Pointer,
    /// An array; the length is `None` if unspecified.
    Array(Option<u32>),
    Function,
}

/// The structures, unions, enumerations and typedefs of one module, read
/// from the symbol area as the variables that use them are decoded:
/// [`Types::check`] makes sure everything a type refers to can be resolved,
/// and fills the caches that [`Types::tagged`] and [`Types::typedef`]
/// answer from.
#[derive(Debug, Clone)]
pub struct Types {
    area: Vec<u8>,
    strings: Vec<u8>,
    tagged: HashMap<u32, Tagged>,
    typedefs: HashMap<u32, (String, Type)>,
}

impl Types {
    fn new(area: Vec<u8>, strings: Vec<u8>) -> Self {
        Types {
            area,
            strings,
            tagged: HashMap::new(),
            typedefs: HashMap::new(),
        }
    }

    /// The structure, union or enumeration at `offset`, which
    /// [`Types::check`] has resolved: all that a [`Type`] of a decoded
    /// variable refers to has been.
    pub fn tagged(&self, offset: u32) -> Option<&Tagged> {
        self.tagged.get(&offset)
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
        let fb = kind.flags();
        if let Some(fb) = fb {
            let known = match kind {
                Record::Member => MEM_BITFIELD | MEM_AGGRN,
                _ => ID_AGGRN,
            } | fb.aggr
                | fb.pointer
                | fb.context
                | fb.typedef
                | fb.next;
            if flags & !known != 0 {
                return Err(Unsupported);
            }
        }
        // A tagless type follows the member: it has no TAG or typedef of its
        // own named, and is not a bit-field.
        if kind == Record::Member
            && flags & MEM_AGGRN != 0
            && flags & (MEM_FLAGS.aggr | MEM_FLAGS.typedef | MEM_BITFIELD) != 0
        {
            return Err(Unsupported);
        }
        let has = |bit: fn(&Flags) -> u8| fb.is_some_and(|f| flags & bit(f) != 0);
        let name = string_at(&self.strings, usize::from(u16_at(area, at + 3)?));
        let mut p = at + 5;
        let mut extra = None;
        if has(|f| f.aggr | f.typedef) {
            extra = Some(u32_at(area, p)?);
            p += 4;
        }
        let attr = u32_at(area, p)?;
        let last = u32_at(area, p + 4)? as i32;
        p += 8;
        let mut bits = None;
        if kind == Record::Member && flags & MEM_BITFIELD != 0 {
            // The last word is the bit offset and the width; the byte offset
            // follows it as a `u16`.
            let word = last as u32;
            // A width of no bits, or of more than a longword, is not a field.
            if !(1..=32).contains(&((word >> 16) & 0xFF)) {
                return Err(Unsupported);
            }
            bits = Some((word >> 24, (word >> 16) & 0xFF, u32::from(u16_at(area, p)?)));
            p += 2;
        }
        let mut levels = Vec::new();
        if has(|f| f.context) {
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
                    CTX_FUNCTION => levels.push(Level::Function),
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
            bits,
            length: p - at,
            levels,
        })
    }

    /// The type an ID or MEM record describes. `following` is where a
    /// typedef of "the structure right after it" finds it.
    fn type_of(&self, raw: &Raw, kind: Record, following: u32) -> Result<Type> {
        let fb = kind.flags().ok_or(Unsupported)?;
        let flags = raw.flags;
        let mut ty = if raw.bits.is_some() {
            // The attr says how big a unit the field is counted in, and
            // whether it is signed, but not what it was declared as.
            let signed = u32::from(raw.attr as u8) & BITS_SIGNED != 0;
            Type::Base(match (raw.attr & 0x07, signed) {
                (0, true) => 0x00,
                (0, false) => 0x08,
                (1, true) => 0x81,
                (1, false) => 0x89,
                (2, true) => 0x02,
                (2, false) => 0x0A,
                _ => return Err(Unsupported),
            })
        } else if flags & fb.typedef != 0 {
            Type::Typedef(raw.extra.ok_or(Unsupported)?)
        } else if flags & fb.aggr != 0 {
            Type::Tagged(raw.extra.ok_or(Unsupported)?)
        } else if (kind == Record::Id && flags & ID_AGGRN != 0)
            || (kind == Record::Member && flags & MEM_AGGRN != 0)
        {
            Type::Tagged(following)
        } else if raw.attr as u8 == VOID_CODE {
            Type::Void
        } else {
            Type::Base(
                base_type(raw.attr as u8)
                    .map(|_| raw.attr as u8)
                    .ok_or(Unsupported)?,
            )
        };
        // The levels from the outside in: the pointer flag, then the CTX
        // records. They apply to the base type from the last to the first.
        let outer = (flags & fb.pointer != 0).then_some(Level::Pointer);
        for level in outer.iter().chain(&raw.levels).rev() {
            ty = match *level {
                Level::Pointer => Type::Pointer(Box::new(ty)),
                Level::Array(length) => Type::Array(Box::new(ty), length),
                Level::Function => Type::Function(Box::new(ty)),
            };
        }
        Ok(ty)
    }

    /// The variable at `at`: its raw record, type and the record's length.
    fn variable(&mut self, at: usize) -> Result<(Raw, Type)> {
        let raw = self.read(at, Record::Id)?;
        let ty = self.type_of(&raw, Record::Id, (at + raw.length) as u32)?;
        self.check(&ty, &mut Vec::new())?;
        if self.is_void(&ty) {
            return Err(Unsupported); // there is no variable of type void
        }
        Ok((raw, ty))
    }

    /// Whether `ty` is `void`, or a typedef of it: what a variable or a
    /// member cannot be. `ty` must have been checked.
    fn is_void(&self, ty: &Type) -> bool {
        match ty {
            Type::Void => true,
            Type::Typedef(o) => self.typedefs.get(o).is_some_and(|(_, t)| self.is_void(t)),
            _ => false,
        }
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

    fn resolve_tagged(&mut self, offset: u32) -> Result<()> {
        if self.tagged.contains_key(&offset) {
            return Ok(());
        }
        let tag = self.read(offset as usize, Record::Tag)?;
        let mut at = offset as usize + tag.length;
        let mut members = Vec::new();
        let mut enumerators = Vec::new();
        let kind = if !is_aggregate(tag.attr, tag.last) {
            // An enumeration: its enumerators follow as IDs, the value in
            // the place of the stack offset. One that is declared and not
            // defined has none, and what follows is not its.
            if tag.flags & TAG_MEMBERS != 0 && !is_incomplete(tag.attr, tag.last) {
                loop {
                    let e = self.read(at, Record::Id)?;
                    enumerators.push((e.name, e.last));
                    at += e.length;
                    if e.flags & ID_NEXT == 0 {
                        break;
                    }
                }
            }
            Kind::Enum
        } else {
            if tag.flags & TAG_MEMBERS != 0 && !is_incomplete(tag.attr, tag.last) {
                loop {
                    let m = self.read(at, Record::Member)?;
                    // A tagless type follows its member.
                    let ty = self.type_of(&m, Record::Member, (at + m.length) as u32)?;
                    let (offset, bits) = match m.bits {
                        Some((bit_offset, size, byte)) => (
                            byte,
                            Some(Bits {
                                offset: bit_offset,
                                size,
                            }),
                        ),
                        None => (m.last as u32, None),
                    };
                    members.push(Member {
                        name: m.name,
                        ty,
                        offset,
                        bits,
                    });
                    at += m.length;
                    if m.flags & MEM_AGGRN != 0 {
                        at = self.tag_end(at, 1)?;
                    }
                    if m.flags & MEM_FLAGS.next == 0 {
                        break;
                    }
                }
            }
            // A union has the low bit of its attr set.
            if tag.attr & 1 != 0 {
                Kind::Union
            } else {
                Kind::Struct
            }
        };
        self.tagged.insert(
            offset,
            Tagged {
                kind,
                name: tag.name,
                size: tag.last as u32,
                members,
                enumerators,
                incomplete: is_incomplete(tag.attr, tag.last),
            },
        );
        Ok(())
    }

    /// The offset after the TAG at `at`, its members or enumerators, and the
    /// tagless TAGs nested in them, which `nesting` levels of them contain it.
    fn tag_end(&self, at: usize, nesting: usize) -> Result<usize> {
        if nesting > MAX_NESTING {
            return Err(Unsupported);
        }
        let tag = self.read(at, Record::Tag)?;
        let mut at = at + tag.length;
        if tag.flags & TAG_MEMBERS == 0 || is_incomplete(tag.attr, tag.last) {
            return Ok(at);
        }
        let aggregate = is_aggregate(tag.attr, tag.last);
        loop {
            if aggregate {
                let m = self.read(at, Record::Member)?;
                at += m.length;
                if m.flags & MEM_AGGRN != 0 {
                    at = self.tag_end(at, nesting + 1)?;
                }
                if m.flags & MEM_FLAGS.next == 0 {
                    return Ok(at);
                }
            } else {
                let e = self.read(at, Record::Id)?;
                at += e.length;
                if e.flags & ID_NEXT == 0 {
                    return Ok(at);
                }
            }
        }
    }

    /// Resolves `ty` and everything it refers to, or fails if any of it can't
    /// be decoded. `seen` stops at a structure already being checked, as
    /// structures can contain pointers to themselves.
    fn check(&mut self, ty: &Type, seen: &mut Vec<Type>) -> Result<()> {
        match ty {
            Type::Base(_) | Type::Void => Ok(()),
            Type::Array(inner, _) => {
                self.check(inner, seen)?;
                // There is no array of `void`, nor of a typedef of it.
                if self.is_void(inner) {
                    return Err(Unsupported);
                }
                Ok(())
            }
            Type::Pointer(inner) | Type::Function(inner) => self.check(inner, seen),
            Type::Tagged(offset) | Type::Typedef(offset) => {
                if seen.contains(ty) {
                    return Ok(());
                }
                seen.push(ty.clone());
                if matches!(ty, Type::Tagged(_)) {
                    self.resolve_tagged(*offset)?;
                    let members: Vec<Type> = self.tagged[offset]
                        .members
                        .iter()
                        .map(|m| m.ty.clone())
                        .collect();
                    members.iter().try_for_each(|m| {
                        self.check(m, seen)?;
                        // There is no member of type `void`, nor of a typedef of it.
                        if self.is_void(m) {
                            return Err(Unsupported);
                        }
                        Ok(())
                    })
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

/// The offset after the chain of TAGs at `at`, with the members or
/// enumerators of each, or `None` if it can't be followed.
fn skip_tags(types: &Types, at: usize) -> Option<usize> {
    let mut at = at;
    loop {
        let flags = *types.area.get(at)?;
        if flags & TAG_SYMBOLIC != 0 && flags & TAG_PRESENT == 0 {
            // A pointer to a tagless tag nested in another's members. Nothing
            // else is known to be set in one.
            if flags & !(TAG_SYMBOLIC | TAG_NEXT) != 0 {
                return None;
            }
            at = at.checked_add(SYMBOLIC_SIZE)?;
            if at > types.area.len() {
                return None;
            }
        } else {
            at = types.tag_end(at, 0).ok()?;
        }
        if flags & TAG_NEXT == 0 {
            return Some(at);
        }
    }
}

/// The offset after the chain of IDs at `at`, or `None` if it can't be
/// followed.
fn skip_ids(types: &Types, at: usize) -> Option<usize> {
    let mut at = at;
    loop {
        let id = types.read(at, Record::Id).ok()?;
        at += id.length;
        if id.flags & ID_NEXT == 0 {
            return Some(at);
        }
    }
}

/// The blocks that end with the BLK at `last`, and come before it, at one
/// level: a block links back to the one before it, and the function, or the
/// block around them, to the last. In source order.
fn read_blocks(
    types: &mut Types,
    last: usize,
    depth: usize,
    seen: &mut HashSet<usize>,
) -> Vec<Block> {
    let mut out = Vec::new();
    let mut at = Some(last);
    // A block is read once, and a function has no more than `MAX_BLOCKS` of
    // them in all: links that loop, or fan out into one another, end here
    // instead of being followed for as long as they are made to go on.
    while let Some(a) = at.filter(|_| depth < MAX_BLOCK_DEPTH && seen.len() < MAX_BLOCKS) {
        if !seen.insert(a) {
            break;
        }
        let Some((block, previous)) = read_block(types, a, depth, seen) else {
            break;
        };
        out.push(block);
        at = previous;
    }
    out.reverse();
    out
}

/// The BLK at `at`, and the offset of the one before it at its level.
fn read_block(
    types: &mut Types,
    at: usize,
    depth: usize,
    seen: &mut HashSet<usize>,
) -> Option<(Block, Option<usize>)> {
    let area = &types.area;
    let flags = *area.get(at)?;
    if flags & !BLK_KNOWN != 0 {
        return None;
    }
    // The offset of the block's variables is a `u32`, like every other offset
    // in the area; the `u16` of zeros that seemed to come before it is its
    // high half.
    let decl = u32_at(area, at + 1).ok()? as usize;
    let mut p = at + 5;
    // The link to the last block inside comes first, then the one to the
    // block before.
    let (mut child, mut previous) = (None, None);
    if flags & BLK_CLINK != 0 {
        child = Some(u32_at(area, p).ok()? as usize);
        p += 4;
    }
    if flags & BLK_SLINK != 0 {
        previous = Some(u32_at(area, p).ok()? as usize);
        p += 4;
    }
    let first_line = u32::from(u16_at(area, p).ok()?);
    let last_line = u32::from(u16_at(area, p + 2).ok()?);
    let autos = if flags & BLK_AUTOS != 0 {
        read_ids(types, decl).0
    } else {
        Vec::new()
    };
    let blocks = child.map_or_else(Vec::new, |c| read_blocks(types, c, depth + 1, seen));
    Some((
        Block {
            first_line,
            last_line,
            autos,
            blocks,
        },
        previous,
    ))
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

/// The variables that the chain of IDs at `at` defines, those it can
/// decode (a declaration without a definition is not one, and neither is
/// a compiler's template for an initialised aggregate, named `?_s_...`),
/// and the offset after the chain, or `None` if it can't be followed to its
/// end.
fn read_global_chain(
    types: &mut Types,
    at: usize,
    is_static: bool,
) -> (Vec<Global>, Option<usize>) {
    let mut out = Vec::new();
    let mut at = at;
    loop {
        let (flags, length) = match types.variable(at) {
            Ok((raw, ty)) => {
                let top = (raw.attr >> 24) as u8;
                // A function is not a variable, nor is the compiler's own.
                let is_function = matches!(ty, Type::Function(_));
                if top & ATTR_DEFINED != 0 && !is_function && !raw.name.starts_with('?') {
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
                Err(Unsupported) => return (out, None),
            },
        };
        at += length;
        if flags & ID_NEXT == 0 {
            return (out, Some(at));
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
    // The FMAPs are 7 bytes, or 11 for a function with blocks.
    let mut fmap = at;
    for _ in 0..count {
        let flags = *area.get(fmap).ok_or(Unsupported)?;
        let span = flags & !FMAP_BLOCKS;
        let off = u32_at(area, fmap + 1)? as usize;
        let mut p = fmap + 5;
        let mut last_block = None;
        if flags & FMAP_BLOCKS != 0 {
            last_block = Some(u32_at(area, p)? as usize);
            p += 4;
        }
        let first = u16_at(area, p)?;
        fmap = p + 2;
        let func = area.get(off..off + FUNC_SIZE).ok_or(Unsupported)?;
        let has = u16_at(func, 0)?;
        let mut cursor = Some(off + FUNC_SIZE);
        let mut params = Vec::new();
        let mut autos = Vec::new();
        let mut statics = Vec::new();
        if let (true, Some(c)) = (has & FUNC_PARMS != 0, cursor) {
            (params, cursor) = read_ids(&mut types, c);
        }
        // The function's own structures, unions and enumerations, and its
        // typedefs, come between the parameters and the `static`s. Their
        // types are found by offset, so the chains only need skipping.
        if let (true, Some(c)) = (has & FUNC_TAGS != 0, cursor) {
            cursor = skip_tags(&types, c);
        }
        if let (true, Some(c)) = (has & FUNC_TDEFS != 0, cursor) {
            cursor = skip_ids(&types, c);
        }
        if let (true, Some(c)) = (has & FUNC_STATS != 0, cursor) {
            (statics, cursor) = read_global_chain(&mut types, c, true);
        }
        if let (true, Some(c)) = (has & FUNC_AUTOS != 0, cursor) {
            (autos, _) = read_ids(&mut types, c);
        }
        let blocks = match last_block {
            Some(last) => read_blocks(&mut types, last, 0, &mut HashSet::new()),
            None => Vec::new(),
        };
        let saved_mask = u16_at(func, 22)?;
        functions.push(Function {
            name: string_at(&strings, usize::from(u16_at(func, 4)?)),
            offset: u32_at(func, 10)?,
            first_line: u32::from(first),
            last_line: u32::from(first) + u32::from(span),
            params,
            autos,
            blocks,
            statics,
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
            globals.extend(read_global_chain(&mut types, list, is_static).0);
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
            Type::Void => "void".to_string(),
            Type::Function(ret) => format!("{}()", type_name(ret, types)),
            Type::Tagged(o) => {
                let t = types.tagged(*o).unwrap();
                let kind = match t.kind {
                    Kind::Struct => "struct",
                    Kind::Union => "union",
                    Kind::Enum => "enum",
                };
                format!("{kind} {}", t.name)
            }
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
        let pt = m.types.tagged(45).unwrap();
        assert_eq!((pt.name.as_str(), pt.size), ("pt", 8));
        assert_eq!(
            pt.members,
            [
                Member {
                    name: "x".into(),
                    ty: int.clone(),
                    offset: 0,
                    bits: None,
                },
                Member {
                    name: "y".into(),
                    ty: int.clone(),
                    offset: 4,
                    bits: None,
                },
            ]
        );
        assert_eq!(
            m.types.typedef(32),
            Some(("PT", &Type::Tagged(45))),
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
        let mut area = vec![ID_FLAGS.context, 0, 0, 0, 0]; // flags, u16, name at 0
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

    // --- Unions, bit-fields, enumerations, void and function types ---

    fn tagged_named<'a>(m: &'a Module, name: &str) -> &'a Tagged {
        (0..m.types.area.len() as u32)
            .filter_map(|o| m.types.tagged(o))
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    fn vars(m: &Module) -> Vec<String> {
        let f = &m.functions[0];
        all(&f.params, &m.types)
            .into_iter()
            .chain(all(&f.autos, &m.types))
            .collect()
    }

    #[test]
    fn members_may_be_arrays_typedefs_structures_pointers_unions_bit_fields_and_enums() {
        let m = parse_hex(data::TY);
        let outer = tagged_named(&m, "outer");
        assert_eq!((outer.kind, outer.size), (Kind::Struct, 70));
        let got: Vec<(String, String, u32)> = outer
            .members
            .iter()
            .map(|x| (x.name.clone(), type_name(&x.ty, &m.types), x.offset))
            .collect();
        let row = |n: &str, t: &str, o| (n.to_string(), t.to_string(), o);
        assert_eq!(
            got,
            [
                row("arr", "int[4]", 0),
                row("name", "char[8]", 16),
                row("m", "myint", 24),
                row("p", "PT", 28),
                row("in", "struct inner", 36),
                row("pi", "struct inner*", 40),
                row("pp", "char**", 44),
                row("ips", "int*[2]", 48),
                row("un", "union u", 56),
                row("bf", "struct bits", 60),
                row("col", "enum color", 62),
                row("fn", "int()*", 66),
            ]
        );
    }

    #[test]
    fn a_union_is_a_tag_whose_attr_has_its_low_bit_set() {
        let m = parse_hex(data::UN);
        for name in ["u1", "u2", "u3"] {
            assert_eq!(tagged_named(&m, name).kind, Kind::Union, "{name}");
        }
        for name in ["pt", "s1", "s2", "s3", "s4"] {
            assert_eq!(tagged_named(&m, name).kind, Kind::Struct, "{name}");
        }
        let u2 = tagged_named(&m, "u2");
        assert_eq!(u2.size, 8);
        assert_eq!(type_name(&u2.members[0].ty, &m.types), "struct pt");
        assert!(
            u2.members.iter().all(|x| x.offset == 0),
            "a union's members are all at 0"
        );
        let u = tagged_named(&m, "u1");
        assert_eq!(
            u.members
                .iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    /// The tag a member's anonymous type is, with the members it has.
    fn anonymous<'a>(m: &'a Module, member: &Member) -> &'a Tagged {
        let Type::Tagged(o) = member.ty else {
            panic!("{} is not a tagged type: {:?}", member.name, member.ty)
        };
        let t = m.types.tagged(o).expect("a decoded tag");
        assert_eq!(t.name, "", "{} has no tag name", member.name);
        t
    }

    fn members_of(t: &Tagged) -> Vec<(&str, u32)> {
        t.members
            .iter()
            .map(|x| (x.name.as_str(), x.offset))
            .collect()
    }

    #[test]
    fn a_member_may_be_a_structure_or_union_with_no_tag_and_it_follows_the_member() {
        let m = parse_hex(data::ANM);
        let multi = tagged_named(&m, "multi");
        assert_eq!((multi.kind, multi.size), (Kind::Struct, 26));
        // The anonymous types are between the members, and every member
        // after them is still found at its own offset.
        assert_eq!(
            members_of(multi),
            [
                ("t", 0),
                ("first", 4),
                ("second", 12),
                ("arr", 16),
                ("ptr", 18),
                ("tail", 22)
            ]
        );
        let by_name = |n: &str| multi.members.iter().find(|x| x.name == n).unwrap();

        let first = anonymous(&m, by_name("first"));
        assert_eq!((first.kind, first.size), (Kind::Struct, 8));
        assert_eq!(members_of(first), [("a", 0), ("b", 4)]);

        // An anonymous union with an anonymous structure in it.
        let second = anonymous(&m, by_name("second"));
        assert_eq!((second.kind, second.size), (Kind::Union, 4));
        assert_eq!(members_of(second), [("l", 0), ("w", 0)]);
        let w = anonymous(&m, &second.members[1]);
        assert_eq!((w.kind, w.size), (Kind::Struct, 4));
        assert_eq!(members_of(w), [("hi", 0), ("lo", 2)]);

        // An array of one, and a pointer to one: the CTX records of the
        // member are before the tag.
        let Type::Array(element, Some(2)) = &by_name("arr").ty else {
            panic!("arr is {:?}", by_name("arr").ty)
        };
        let Type::Tagged(o) = **element else {
            panic!("arr's elements are {element:?}")
        };
        assert_eq!(members_of(m.types.tagged(o).unwrap()), [("c", 0)]);
        let Type::Pointer(pointee) = &by_name("ptr").ty else {
            panic!("ptr is {:?}", by_name("ptr").ty)
        };
        let Type::Tagged(o) = **pointee else {
            panic!("ptr points at {pointee:?}")
        };
        assert_eq!(members_of(m.types.tagged(o).unwrap()), [("p", 0)]);

        // The variable is not left out for them.
        let gm: Vec<_> = m.globals.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(gm, ["gm"]);
    }

    #[test]
    fn a_typedef_of_an_anonymous_structure_may_have_anonymous_members_too() {
        let m = parse_hex(data::ANL);
        let (name, ty) = m.types.typedef(32).expect("the typedef at 32");
        assert_eq!(name, "TT");
        let Type::Tagged(o) = *ty else {
            panic!("TT is {ty:?}")
        };
        let tt = m.types.tagged(o).unwrap();
        assert_eq!((tt.kind, tt.size), (Kind::Struct, 6));
        assert_eq!(members_of(tt), [("a", 0), ("u", 4)]);
        let u = anonymous(&m, &tt.members[1]);
        assert_eq!((u.kind, u.size), (Kind::Union, 2));
        assert_eq!(members_of(u), [("c", 0), ("s", 0)]);
        assert_eq!(m.globals.len(), 1, "gt");
    }

    #[test]
    fn a_functions_tags_with_anonymous_members_are_skipped_to_find_its_variables() {
        let m = parse_hex(data::ANL);
        let f = &m.functions[0];
        // `struct loc` has an anonymous structure in it, and `anon_local`'s
        // anonymous union has one: the chain of TAGs has the records that
        // point at them as well, before the variables that follow.
        assert_eq!(
            all(&f.autos, &m.types),
            [
                "l:struct loc@sp-12",
                "anon_local:union @sp-16",
                "after:int@reg6"
            ]
        );
        let loc = tagged_named(&m, "loc");
        assert_eq!(members_of(loc), [("k", 0), ("pt", 4)]);
        assert_eq!(
            members_of(anonymous(&m, &loc.members[1])),
            [("x", 0), ("y", 4)]
        );
        // `main`, after them, is still found.
        assert_eq!(m.functions.len(), 2);
    }

    #[test]
    fn a_member_may_be_an_anonymous_enumeration() {
        let m = parse_hex(data::ANE);
        let holder = tagged_named(&m, "holder");
        assert_eq!(
            members_of(holder),
            [("lvl", 0), ("c", 4), ("next", 8), ("zz", 12)]
        );
        let lvl = anonymous(&m, &holder.members[0]);
        assert_eq!((lvl.kind, lvl.size), (Kind::Enum, 4));
        assert_eq!(
            lvl.enumerators,
            [("LO".to_string(), 0), ("HI".to_string(), 1)]
        );
        // The members after it are the ones of `holder`.
        assert_eq!(
            anonymous(&m, &holder.members[3])
                .members
                .iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>(),
            ["z"]
        );
        let f = &m.functions[0];
        assert_eq!(
            all(&f.autos, &m.types),
            [
                "e:enum @reg7",
                "fp:struct fwd*@reg13",
                "ws:struct @sp-4",
                "last:int@reg6"
            ]
        );
    }

    #[test]
    fn a_member_cannot_be_tagless_and_name_a_tag_a_typedef_or_be_a_bit_field() {
        let record = |flags: u8| {
            let mut area = vec![flags, 0, 0, 0, 0, 0, 0, 0, 0x02, 0, 0, 0, 0];
            area.extend([0; 6]);
            Types::new(area, b"m\0".to_vec())
        };
        assert!(record(MEM_AGGRN).read(0, Record::Member).is_ok());
        for other in [MEM_FLAGS.aggr, MEM_FLAGS.typedef, MEM_BITFIELD] {
            assert!(
                record(MEM_AGGRN | other).read(0, Record::Member).is_err(),
                "{other:#x}"
            );
        }
    }

    #[test]
    fn a_record_in_a_chain_of_tags_with_unknown_flags_ends_the_walk() {
        // A SymbolicTag with a flag nothing knows: not skipped by guessing.
        let types = Types::new(vec![0x24, 0, 0, 0, 0x20], b"\0".to_vec());
        assert_eq!(skip_tags(&types, 0), None);
        // A plain one ends the chain after its 5 bytes.
        let types = Types::new(vec![0x04, 0, 0, 0, 0x20], b"\0".to_vec());
        assert_eq!(skip_tags(&types, 0), Some(5));
    }

    #[test]
    fn a_tag_declared_and_not_defined_is_an_incomplete_structure_union_or_enumeration() {
        let m = parse_hex(data::INC);
        // It has the members flag, but no members follow it.
        for (name, kind) in [
            ("sfwd", Kind::Struct),
            ("ufwd", Kind::Union),
            ("efwd", Kind::Enum),
        ] {
            let t = tagged_named(&m, name);
            assert_eq!((t.kind, t.size, t.incomplete), (kind, 0, true), "{name}");
            assert!(t.members.is_empty() && t.enumerators.is_empty(), "{name}");
        }
        let holder = tagged_named(&m, "holder");
        assert!(!holder.incomplete);
        assert_eq!(members_of(holder), [("a", 0), ("b", 4)]);
        let mut globals: Vec<String> = m
            .globals
            .iter()
            .map(|g| format!("{}:{}", g.name, type_name(&g.ty, &m.types)))
            .collect();
        globals.sort();
        assert_eq!(
            globals,
            [
                "gh:struct holder",
                "pe:enum efwd*",
                "ps:struct sfwd*",
                "pu:union ufwd*"
            ]
        );
        let f = &m.functions[0];
        assert_eq!(all(&f.params, &m.types), ["p:struct sfwd*@reg13"]);
        assert_eq!(
            all(&f.autos, &m.types),
            ["q:union ufwd*@sp-4", "after:int@reg7"]
        );
    }

    #[test]
    fn nothing_after_an_incomplete_tag_is_its_members_in_a_chain_of_tags() {
        // The TAG has the members flag (0x10) as a defined one does; what follows
        // is a SymbolicTag, which is the next record of the chain.
        let mut area = vec![0x1a, 0, 0, 0, 0, 0, 0x50, 0, 0, 0, 0, 0, 0];
        area.extend([0x04, 0, 0, 0, 0x20]);
        let types = Types::new(area, b"\0".to_vec());
        assert_eq!(types.tag_end(0, 0), Ok(13));
        assert_eq!(skip_tags(&types, 0), Some(18));
    }

    #[test]
    fn tags_nested_deeper_than_any_declaration_are_not_decoded() {
        // A member that says its type follows, and a tag that has that member
        // again: each 13 bytes. Nothing real nests this far, and a block that
        // does must not recurse as far as it is long.
        let mut area = Vec::new();
        for _ in 0..40 {
            // TAG: members, a structure; MEM: "aggrn", the last member.
            area.extend([0x18, 0, 0, 0, 0, 0x10, 0, 0, 0x90, 0, 0, 0, 4]);
            area.extend([MEM_AGGRN, 0, 0, 0, 0, 0, 0, 0, 0x02, 0, 0, 0, 0]);
        }
        let types = Types::new(area, b"\0".to_vec());
        assert!(types.tag_end(0, 0).is_err());
    }

    #[test]
    fn an_enumeration_has_its_enumerators_with_their_values() {
        let m = parse_hex(data::UN);
        let e = tagged_named(&m, "e1");
        assert_eq!((e.kind, e.size), (Kind::Enum, 4));
        assert_eq!(
            e.enumerators,
            [
                ("A".to_string(), 0),
                ("B".to_string(), 5),
                ("C".to_string(), -2)
            ]
        );
        assert!(e.members.is_empty());
        // A variable of the type refers to the TAG.
        assert!(
            vars(&m).contains(&"h:enum e1@sp-48".to_string()),
            "{:?}",
            vars(&m)
        );
    }

    #[test]
    fn bit_fields_say_where_they_are_counted_from_the_most_significant_bit() {
        // `struct b1 { unsigned a:3; unsigned b:5; int c:8; }` was 0xB1 0xFD
        // for 5, 17, -3: a is the top three bits of the first byte.
        let m = parse_hex(data::BF);
        let bits = |t: &Tagged| -> Vec<(String, u32, u32, u32)> {
            t.members
                .iter()
                .filter_map(|x| {
                    let b = x.bits?;
                    Some((x.name.clone(), x.offset, b.offset, b.size))
                })
                .collect()
        };
        let row = |n: &str, o, b, s| (n.to_string(), o, b, s);
        assert_eq!(
            bits(tagged_named(&m, "b1")),
            [row("a", 0, 0, 3), row("b", 0, 3, 5), row("c", 0, 8, 8)]
        );
        // Fields run on past the unit they started in: `h:5` is bits 23 to 27,
        // across the third and fourth bytes (see the bytes in the test below).
        let b2 = tagged_named(&m, "b2");
        assert_eq!(
            bits(b2).iter().map(|r| (r.2, r.3)).collect::<Vec<_>>(),
            [
                (0, 3),
                (3, 3),
                (6, 2),
                (8, 2),
                (10, 4),
                (14, 4),
                (18, 5),
                (23, 5)
            ]
        );
        // A byte offset for the unit, which is not always 0: `pad` is a char.
        let b3 = tagged_named(&m, "b3");
        assert_eq!(b3.members[0].bits, None);
        assert_eq!(
            bits(b3),
            [row("x", 2, 0, 4), row("y", 2, 4, 12), row("z", 6, 0, 20)]
        );
    }

    #[test]
    fn a_bit_field_is_unsigned_unless_declared_signed_and_its_unit_is_the_structures() {
        // SAS/C treats a plain `int` bit-field as unsigned: -2 stored in a
        // 3-bit one reads back as 6. Only `signed` sets the attr's 0x40.
        let m = parse_hex(data::SG);
        let s = tagged_named(&m, "s");
        let types: Vec<(String, Type)> = s
            .members
            .iter()
            .map(|x| (x.name.clone(), x.ty.clone()))
            .collect();
        let (unsigned_short, signed_short) = (Type::Base(0x89), Type::Base(0x81));
        assert_eq!(
            types,
            [
                ("a".to_string(), unsigned_short.clone()), // int
                ("b".to_string(), signed_short),           // signed int
                ("c".to_string(), unsigned_short.clone()), // unsigned int
                ("d".to_string(), unsigned_short.clone()), // char
                ("e".to_string(), unsigned_short),         // short
            ],
            "the unit's size is the structure's (two bytes here), not the declared type's"
        );
        // A structure of four bytes has an `int` unit.
        let bf = parse_hex(data::BF);
        let b2 = tagged_named(&bf, "b2");
        assert_eq!(b2.members[0].ty, Type::Base(0x0A));
    }

    #[test]
    fn void_and_function_types_decode() {
        let m = parse_hex(data::VD);
        assert_eq!(
            vars(&m),
            [
                "p:void*@reg13",
                "f:void()*@sp+8",
                "h:handler@sp+12",
                "n:struct node*@reg11",
                "unused:double*@sp+20",
                "q:void*@reg10",
                "ff:void()**@sp-4",
                "hs:handler[2]@sp-12",
                "ull:unsigned long@sp-16",
            ]
        );
        let node = tagged_named(&m, "node");
        let got: Vec<(String, String)> = node
            .members
            .iter()
            .map(|x| (x.name.clone(), type_name(&x.ty, &m.types)))
            .collect();
        assert_eq!(
            got,
            [
                ("next".to_string(), "struct node*".to_string()),
                ("data".to_string(), "void*".to_string()),
                ("cb".to_string(), "void()*".to_string()),
                ("cmp".to_string(), "int()*".to_string()),
            ]
        );
        // `typedef void (*handler)(int)`: a pointer to a function returning void.
        assert_eq!(
            m.types.typedef(32).map(|(n, t)| (n, t.clone())),
            Some((
                "handler",
                Type::Pointer(Box::new(Type::Function(Box::new(Type::Void))))
            ))
        );
    }

    #[test]
    fn there_is_no_variable_of_type_void_nor_an_array_of_it() {
        // An ID whose attr is `void` and with no pointer level.
        let mut area = vec![0x00, 0, 0, 0, 0, 0, 0, 0, 0x07, 0, 0, 0, 0];
        assert!(
            Types::new(area.clone(), b"x\0".to_vec())
                .variable(0)
                .is_err()
        );
        // The same with an array level: `void a[3]`.
        area[0] = ID_FLAGS.context;
        area.extend([CTX_ARRAY, 0, 0, 0, 3]);
        assert!(Types::new(area, b"x\0".to_vec()).variable(0).is_err());
    }

    #[test]
    fn a_function_with_statics_still_has_its_autos_and_the_statics_are_module_relative() {
        let m = parse_hex(data::ST);
        let [f1, f2, main] = &m.functions[..] else {
            panic!("three functions")
        };
        assert_eq!(
            (f1.name.as_str(), f2.name.as_str(), main.name.as_str()),
            ("f1", "f2", "main")
        );
        assert_eq!(all(&f1.params, &m.types), ["a:int@reg7"]);
        assert_eq!(
            all(&f1.autos, &m.types),
            ["local:int@sp-4"],
            "the chain after the statics"
        );
        let got: Vec<(String, String, bool, u32)> = f1
            .statics
            .iter()
            .map(|g| (g.name.clone(), type_name(&g.ty, &m.types), g.bss, g.offset))
            .collect();
        let row = |n: &str, t: &str, b, o| (n.to_string(), t.to_string(), b, o);
        assert_eq!(
            got,
            [
                row("counter", "int", true, 0),
                row("table", "int[3]", false, 0)
            ]
        );
        assert!(f1.statics.iter().all(|g| g.is_static));
        // A function with only statics.
        assert_eq!(f2.statics.len(), 1);
        assert_eq!(
            (
                f2.statics[0].name.as_str(),
                f2.statics[0].bss,
                f2.statics[0].offset
            ),
            ("only", true, 4)
        );
        assert!(f2.params.is_empty() && f2.autos.is_empty());
    }

    #[test]
    fn the_compilers_templates_for_initialised_aggregates_are_not_variables() {
        // `?_s_p`, `?_s_q`, `?_s_r` are the static copies that `p`, `q` and `r`
        // are initialised from; the locals after them are still found.
        let m = parse_hex(data::BF);
        let main = &m.functions[0];
        assert_eq!(
            all(&main.autos, &m.types),
            [
                "p:struct b1@sp-4",
                "q:struct b2@sp-8",
                "r:struct b3@sp-18",
                "t:unsigned char*@reg13",
                "i:int@reg7"
            ]
        );
        assert!(
            main.statics.is_empty(),
            "the templates are not statics of the program"
        );
    }

    #[test]
    fn an_enumeration_declared_and_not_defined_has_no_enumerators_and_takes_nothing_after_it() {
        // A TAG for an enum, without the members flag, then a record that is
        // not an enumerator of it: an ID of a variable.
        let mut area = vec![0x20, 0, 0, 0, 0, 0, 0, 0, 0x02, 0, 0, 0, 0x04];
        area.extend([0x00, 0, 0, 0, 0, 0, 0, 0, 0x02, 0, 0, 0, 0x07]);
        let mut types = Types::new(area, b"e\0".to_vec());
        types.resolve_tagged(0).unwrap();
        let t = types.tagged(0).unwrap();
        assert_eq!((t.kind, t.size), (Kind::Enum, 4));
        assert!(t.enumerators.is_empty());
    }

    #[test]
    fn a_function_is_not_a_global_variable() {
        // A defined ID that is a function returning int: context flag, a FUNC level.
        let mut area = vec![ID_FLAGS.context, 0, 0, 0, 0, 0x01, 0, 0, 0x02, 0, 0, 0, 0];
        area.push(CTX_FUNCTION);
        let mut types = Types::new(area, b"f\0".to_vec());
        let (globals, end) = read_global_chain(&mut types, 0, false);
        assert!(globals.is_empty());
        assert_eq!(end, Some(14), "the chain is still followed past it");
    }

    #[test]
    fn a_bit_field_of_no_width_or_more_than_a_longword_is_not_a_field() {
        let record = |width: u8| {
            // flags: bit-field; attr: unsigned, unit class 2; last: bit offset 0, the width.
            let mut area = vec![MEM_BITFIELD, 0, 0, 0, 0, 0, 0, 0, 0x0A, 0, width, 0, 0];
            area.extend([0, 0]); // the byte offset
            Types::new(area, b"b\0".to_vec())
        };
        assert!(record(5).read(0, Record::Member).is_ok());
        assert!(record(0).read(0, Record::Member).is_err());
        assert!(record(40).read(0, Record::Member).is_err());
    }

    // --- Blocks, and the function's own tags and typedefs ---

    fn block_vars(b: &Block, types: &Types) -> (u32, u32, Vec<String>) {
        (b.first_line, b.last_line, all(&b.autos, types))
    }

    #[test]
    fn a_function_after_one_with_blocks_is_found_because_its_fmap_is_longer() {
        // An FMAP is 7 bytes, or 11 with the link to the function's blocks.
        for hex in [data::SC2, data::BK, data::B2] {
            let m = parse_hex(hex);
            assert_eq!(
                m.functions.last().map(|f| f.name.as_str()),
                Some("main"),
                "the last function"
            );
        }
        let m = parse_hex(data::BK);
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["g", "h", "main"]);
        // The line span is the low seven bits: 0x96 is 22 lines, not 150.
        assert_eq!(
            (m.functions[0].first_line, m.functions[0].last_line),
            (4, 26)
        );
    }

    #[test]
    fn a_functions_own_tags_and_typedefs_are_skipped_to_find_its_variables() {
        let m = parse_hex(data::SC2);
        let f = &m.functions[0];
        assert_eq!(all(&f.params, &m.types), ["a:int@reg7"]);
        assert_eq!(
            all(&f.autos, &m.types),
            ["t:local_t@reg6", "s:struct lt@sp-8"],
            "after `struct lt`, `enum le` and the typedef `local_t`"
        );
        let lt = tagged_named(&m, "lt");
        assert_eq!(lt.members.len(), 2);
        // `enum le` is not used by a variable, so nothing has read it yet.
        let mut types = m.types.clone();
        types.resolve_tagged(110).unwrap();
        let le = types.tagged(110).unwrap();
        assert_eq!((le.kind, le.name.as_str()), (Kind::Enum, "le"));
        assert_eq!(
            le.enumerators,
            [("LE_A".to_string(), 0), ("LE_B".to_string(), 1)]
        );
    }

    #[test]
    fn blocks_have_their_own_variables_and_lines() {
        let m = parse_hex(data::SC2);
        let blocks: Vec<_> = m.functions[0]
            .blocks
            .iter()
            .map(|b| block_vars(b, &m.types))
            .collect();
        assert_eq!(
            blocks,
            [
                (
                    11,
                    15,
                    vec![
                        "inner:int@sp-12".to_string(),
                        "s2:struct lt@sp-20".to_string()
                    ]
                ),
                (17, 19, vec!["inner:char@sp-9".to_string()]),
            ],
            "two blocks that each declare `inner`, in source order"
        );
    }

    #[test]
    fn blocks_nest_and_follow_each_other_through_their_links() {
        let m = parse_hex(data::BK);
        let g = &m.functions[0];
        let top: Vec<_> = g
            .blocks
            .iter()
            .map(|b| (b.first_line, b.last_line))
            .collect();
        assert_eq!(
            top,
            [(6, 20), (22, 24)],
            "b1 and c1, the function links to the last"
        );
        let b1 = &g.blocks[0];
        let inner: Vec<_> = b1
            .blocks
            .iter()
            .map(|b| (b.first_line, b.last_line))
            .collect();
        assert_eq!(
            inner,
            [(8, 14), (16, 18)],
            "b2, then b2b, which links back to it"
        );
        let b2 = &b1.blocks[0];
        assert_eq!(b2.blocks.len(), 1);
        assert_eq!(all(&b2.blocks[0].autos, &m.types), ["b3:int@sp-12"]);
        assert_eq!(all(&g.blocks[1].autos, &m.types), ["c1:int@sp-4"]);
        assert_eq!(m.functions[1].blocks.len(), 1);
    }

    #[test]
    fn a_block_with_a_block_before_it_and_one_inside_has_both_links() {
        // The link to the block inside comes first in the record, then the one before.
        let m = parse_hex(data::B2);
        let k = &m.functions[0];
        let top: Vec<_> = k
            .blocks
            .iter()
            .map(|b| (b.first_line, b.last_line))
            .collect();
        assert_eq!(top, [(5, 7), (9, 15)]);
        assert!(k.blocks[0].blocks.is_empty());
        assert_eq!(k.blocks[1].blocks.len(), 1);
        assert_eq!(all(&k.blocks[1].blocks[0].autos, &m.types), ["c:int@sp-8"]);
        assert_eq!(all(&k.blocks[1].autos, &m.types), ["b:int@sp-4"]);
    }

    #[test]
    fn a_block_whose_links_loop_is_not_followed_forever() {
        // A BLK whose link to the block before it is itself.
        let mut area = vec![BLK_AUTOS | BLK_SLINK, 0, 0, 0, 0];
        area.extend(0u32.to_be_bytes()); // the link: back to offset 0
        area.extend([0, 5, 0, 6]); // lines
        let mut types = Types::new(area, b"x\0".to_vec());
        let blocks = read_blocks(&mut types, 0, 0, &mut HashSet::new());
        assert_eq!(blocks.len(), 1, "read once, not again through its own link");
    }

    #[test]
    fn the_functions_attr_gives_its_return_type_and_calling_convention_and_the_fp_registers_saved()
    {
        let m = parse_hex(data::FVFP);
        let names: Vec<&str> = m.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["fd", "ss", "ii", "sa", "as", "va", "ra", "main"]);
        // Its frame includes the FP registers it saves, 12 bytes each: D7 (4),
        // FP6 and FP7 (24), and a float (4).
        assert_eq!(m.functions[0].frame, 32);
        assert_eq!(m.functions[0].saved, [7]);
    }

    #[test]
    fn blocks_that_link_into_each_other_are_read_once_each_and_end() {
        // A block that is its own previous sibling and its own last child: the
        // links, followed as they say, would not end.
        let mut area = vec![BLK_AUTOS | BLK_SLINK | BLK_CLINK, 0, 0, 0, 0];
        area.extend(0u32.to_be_bytes()); // inside: itself
        area.extend(0u32.to_be_bytes()); // before: itself
        area.extend([0, 5, 0, 6]);
        let mut types = Types::new(area, b"x\0".to_vec());
        let mut seen = HashSet::new();
        let blocks = read_blocks(&mut types, 0, 0, &mut seen);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].blocks.is_empty());
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn a_typedef_of_void_is_not_a_variable_a_member_or_an_element() {
        // A typedef ID of `void` at 0; a variable ID of that typedef at 13.
        let mut area = vec![0x00, 0, 0, 0, 0, 0, 0, 0, VOID_CODE, 0, 0, 0, 0];
        area.extend([ID_FLAGS.typedef, 0, 0, 0, 0]);
        area.extend(0u32.to_be_bytes()); // the typedef's offset
        area.extend([0, 0, 0, 0, 0, 0, 0, 0]);
        let mut types = Types::new(area.clone(), b"v\0".to_vec());
        assert!(types.variable(13).is_err(), "`V v;` with `typedef void V;`");
        // A pointer to it is fine: `V *p;`.
        let mut pointer = area;
        pointer[13] |= ID_FLAGS.pointer;
        let mut types = Types::new(pointer, b"v\0".to_vec());
        assert!(types.variable(13).is_ok());
    }

    #[test]
    fn a_blocks_variables_may_be_further_into_the_area_than_a_u16_reaches() {
        // A 70000-byte symbol area, with the block at 0 and its variable at 69900.
        let mut area = vec![0u8; 70_000];
        area[0] = BLK_AUTOS;
        area[1..5].copy_from_slice(&69_900u32.to_be_bytes());
        area[5..9].copy_from_slice(&[0, 3, 0, 4]); // lines
        area[69_900 + 7] = 0x02; // an `int`, in the attr's low byte
        area[69_900 + 12] = 0xFC; // at -4
        area[69_900 + 9..69_900 + 13].copy_from_slice(&(-4i32).to_be_bytes());
        let mut types = Types::new(area, b"v\0".to_vec());
        let blocks = read_blocks(&mut types, 0, 0, &mut HashSet::new());
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].autos.len(), 1);
        assert_eq!(blocks[0].autos[0].name, "v");
        assert_eq!(blocks[0].autos[0].location, Location::Stack(-4));
    }
}
