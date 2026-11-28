//! `keymap.library` (issue #462): `MapRawKey`, `MapANSI`,
//! `AskKeyMapDefault` and `SetKeyMapDefault`, over real `struct KeyMap`s.
//!
//! `keymap.library` is ROM-resident on every 3.x Kickstart, so a program
//! that opens it and gets `NULL` sees a broken system; amitools added its
//! FD in v0.10.0 for the same reason. `console.device`'s `RawKeyConvert`
//! ([`crate::console`]) goes through the same decoder: it is documented
//! as `MapRawKey` with the default keymap, and on Kickstart 3.1 the two
//! agree on every single event the probe tried (8985 of them).
//!
//! # Ground truth
//!
//! The `struct KeyMap` layout is documented: NDK 3.2
//! `libraries/keymap.h`, and the RKRM Libraries' keymap chapter for how
//! the key types, string descriptors and dead-key descriptors are read.
//! Everything the documents leave open was measured with
//! `tools/keymapprobe/` on real Kickstart 3.1 (40.63, A600, 68000;
//! `keymap.library` 40.4) under Copperline, before any `SetMap`: every
//! raw code under 25 qualifier sets, after each dead key under nine, the
//! dead key's own qualifier varied, `MapANSI` of every byte and of some
//! strings, and `RawKeyConvert` against `MapRawKey`. Its output is
//! committed as `tests/data/keymap-ks31.txt` and this module's tests
//! check every row of it, as [`crate::console`]'s do for the older
//! `RawKeyConvert` probe.
//!
//! # The default keymap
//!
//! [`DEFAULT_KEYS`] is the ROM's built-in usa keymap, key by key, in
//! `struct KeyMap` terms: each key's type and its four bytes, strings
//! or dead-key pairs, as the probe's dump of `AskKeyMapDefault()`'s
//! tables shows them. [`layout`] lays it out as a real `struct KeyMap`;
//! `AskKeyMapDefault` does that once in guest memory and keeps the copy
//! for the rest of the run (the autodoc promises it "will remain in
//! memory till the machine is reset"). `MapRawKey`/`MapANSI` with a
//! `NULL` keymap read the same layout host-side ([`HOST_DEFAULT`]) unless
//! `SetKeyMapDefault` installed another: the ROM's own keymap is in ROM,
//! so writing into the copy doesn't change the default there either.
//!
//! # `MapRawKey` (LVO -42)
//!
//! `actual = MapRawKey(event, buffer, length, keyMap)`, `A0`/`A1`/`D1`/
//! `A2`. Measured:
//!
//! - Only `IECLASS_RAWKEY` events with a code below `$78` give bytes:
//!   key-ups (`IECODE_UP_PREFIX`), codes above `$FF`, other classes and
//!   the special codes `$78`-`$7F` give none, though the ROM's tables
//!   have entries for those that aren't `KCF_NOP`. `ie_SubClass` is
//!   ignored, and so is `ie_NextEvent`: "The event list is not
//!   traversed."
//! - `length` is compared unsigned, as a word: `-1` lets the bytes
//!   through. If they don't fit, the result is `-1` with nothing written.
//! - With `IEQUALIFIER_REPEAT`, a key whose `km_*Repeatable` bit is clear
//!   gives nothing. Caps Lock acts as Shift for a key whose
//!   `km_*Capsable` bit is set. Either Shift, either Alt and Ctrl are the
//!   three qualifiers; the Amiga keys and the numeric-pad bit change
//!   nothing.
//! - A qualifier the key's type doesn't name is ignored; the ones it
//!   does name pick the entry, Shift as the lowest bit, then Alt, then
//!   Ctrl (the documented order, for all three kinds of entry).
//! - `KC_VANILLA` with Ctrl does **not** use "the code for the key alone
//!   with bits 6 and 5 set to 0" as the RKRM says. It uses the key
//!   alone's character, or the shifted one with Shift, and the shifted
//!   one also whenever the chosen character lacks bit 6 (`$40`); then
//!   bits 5 and 6 are cleared, and Alt sets bit 7. So Ctrl+`2` is `$00`
//!   (from `@`), Ctrl+`6` `$1E` (from `^`), Ctrl+`` ` `` `$00` and
//!   Ctrl+Alt+`Q` `$91`.
//! - A dead key is found from `ie_Prev1DownCode`/`ie_Prev1DownQual`,
//!   read with that key's own type and qualifiers like any other (Caps
//!   Lock included): the same `DPF_DEAD` pair that makes it give no
//!   bytes gives the index into the next key's `DPF_MOD` table.
//!   `ie_Prev2DownCode`/`Qual` only matter for a double-dead key, whose
//!   index has a factor in its high nibble (`DP_2DFACSHIFT`); the usa
//!   keymap has none, so that path follows the RKRM unmeasured.
//!
//! # `MapANSI` (LVO -48)
//!
//! `actual = MapANSI(string, count, buffer, length, keyMap)`, `A0`/`D0`/
//! `A1`/`D1`/`A2`: the code/qualifier pairs that would type `string`.
//! `length` counts pairs. Measured, for the default keymap:
//!
//! - Every byte `$00`-`$FF` has a mapping: one pair, or two for a dead
//!   key and the key it changes (`$E9` is Alt+F then `E`).
//! - At each point the longest match wins, so a key's string is found
//!   before its characters one by one: `$9B A` is the cursor-up key, not
//!   Alt+Esc then `A`. Then the fewest pairs, then the qualifiers in the
//!   order none, Shift, Alt, Shift+Alt, Ctrl, Shift+Ctrl, Ctrl+Alt,
//!   Shift+Ctrl+Alt, and then the lowest raw code: `*` is the keypad's,
//!   not Shift+`8`; `$0D` is Enter (`$43`), not Return.
//! - The qualifier byte is `IEQUALIFIER_LSHIFT`, `IEQUALIFIER_LALT` and
//!   `IEQUALIFIER_CONTROL`. Only the qualifiers a key's type names are
//!   tried, and for `KC_VANILLA` with Ctrl only the characters with bit
//!   6 set: Ctrl+`6` is never generated, so `$1E` is Shift+Ctrl+`` ` ``.
//! - `count` is a byte count (a `NUL` maps like any byte; `0` gives 0).
//!   If the next character's pairs don't fit, the result is `-1`, with
//!   the earlier characters' pairs written and nothing of that one's.
//!
//! A character no key gives makes the result 0, as the autodoc says;
//! the usa keymap has none, so what is left in the buffer then is not
//! measured. Here it holds the pairs of the characters before it.
//!
//! # What fails the run instead
//!
//! Each of these stops the run with a [`DispatchError::HandlerFailed`]
//! naming the call, rather than returning bytes volamos can't vouch for.
//! The first three are about the keymap, and the default one has none
//! of them; the rest are about the arguments, whatever the keymap:
//!
//! - A key-up event for a key whose type has `KCF_DOWNUP`.
//! - A key type with both `KCF_STRING` and `KCF_DEAD`.
//! - `MapANSI` over a keymap with double-dead keys, which this
//!   implementation doesn't search.
//! - `MapANSI` with a negative `count` or `length` (a `-1` count does not
//!   mean "up to the `NUL`"), or a `string` running past the end of
//!   memory.
//! - `SetKeyMapDefault(NULL)`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext, KEYMAP_LIBRARY_BASE, LibraryTable};
use crate::lvos::keymap::KEYMAP_LVOS;
use crate::memory::AddressSpace;

/// The library's name, for error reports.
pub(crate) const KEYMAP_NAME: &str = "keymap.library";

// `struct InputEvent` (NDK `devices/inputevent.h`).
pub(crate) const IE_NEXT_EVENT: u32 = 0;
pub(crate) const IE_CLASS: u32 = 4;
pub(crate) const IE_CODE: u32 = 6;
pub(crate) const IE_QUALIFIER: u32 = 8;
/// `ie_Prev1DownCode`, `ie_Prev1DownQual`, `ie_Prev2DownCode` and
/// `ie_Prev2DownQual`: the `ie_position` union's dead-key bytes.
const IE_PREV1_DOWN_CODE: u32 = 10;
const IE_PREV1_DOWN_QUAL: u32 = 11;
const IE_PREV2_DOWN_CODE: u32 = 12;
const IE_PREV2_DOWN_QUAL: u32 = 13;

pub(crate) const IECLASS_RAWKEY: u8 = 0x01;
const IECODE_UP_PREFIX: u16 = 0x80;
const IEQUALIFIER_LSHIFT: u8 = 0x01;
const IEQUALIFIER_SHIFT: u16 = 0x0001 | 0x0002;
const IEQUALIFIER_CAPSLOCK: u16 = 0x0004;
const IEQUALIFIER_CONTROL: u16 = 0x0008;
const IEQUALIFIER_LALT: u8 = 0x10;
const IEQUALIFIER_ALT: u16 = 0x0010 | 0x0020;
const IEQUALIFIER_REPEAT: u16 = 0x0200;

/// The first raw code that never gives bytes, whatever the keymap says
/// (measured; see the module docs).
const FIRST_SPECIAL_CODE: u8 = 0x78;

// `struct KeyMap` (NDK `libraries/keymap.h`): eight pointers.
const KM_LO_KEY_MAP_TYPES: u32 = 0;
const KM_LO_KEY_MAP: u32 = 4;
const KM_LO_CAPSABLE: u32 = 8;
const KM_LO_REPEATABLE: u32 = 12;
const KM_HI_KEY_MAP_TYPES: u32 = 16;
const KM_HI_KEY_MAP: u32 = 20;
const KM_HI_CAPSABLE: u32 = 24;
const KM_HI_REPEATABLE: u32 = 28;
const KEYMAP_SIZE: u32 = 32;

// Key types (NDK `libraries/keymap.h`).
const KC_NOQUAL: u8 = 0x00;
const KCF_SHIFT: u8 = 0x01;
const KCF_ALT: u8 = 0x02;
const KCF_CONTROL: u8 = 0x04;
const KC_VANILLA: u8 = 0x07;
const KCF_DOWNUP: u8 = 0x08;
const KCF_DEAD: u8 = 0x20;
const KCF_STRING: u8 = 0x40;
const KCF_NOP: u8 = 0x80;
const KC_QUALIFIERS: u8 = KC_VANILLA;

// Dead prefix bytes.
const DPF_MOD: u8 = 0x01;
const DPF_DEAD: u8 = 0x08;
const DP_2DINDEXMASK: u8 = 0x0F;
const DP_2DFACSHIFT: u8 = 4;

/// One raw key in [`DEFAULT_KEYS`], with its full key type byte.
enum Entry {
    /// `KCF_NOP`: gives nothing.
    Nop,
    /// The four bytes of a plain entry, key alone first: the reverse of
    /// their order in the entry's longword.
    Chars(u8, [u8; 4]),
    /// `KCF_STRING`: one string per qualifier combination.
    Strings(u8, &'static [&'static [u8]]),
    /// `KCF_DEAD`: one pair per qualifier combination.
    Dead(u8, &'static [Pair]),
}

/// A dead-key descriptor's pair.
enum Pair {
    /// Flag 0: the byte itself.
    Out(u8),
    /// `DPF_DEAD`: a dead key, with its index.
    Dead(u8),
    /// `DPF_MOD`: a deadable key's table, the byte with no dead key first.
    Mod(&'static [u8]),
}

/// The ROM's built-in usa keymap, raw codes `$00`-`$7F` (see the module
/// docs). The entries for `$78` up are `Nop`: those codes never give
/// bytes anyway.
#[rustfmt::skip]
static DEFAULT_KEYS: [Entry; 0x80] = [
    Entry::Chars(KC_VANILLA, *b"`~`~"), // $00
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'1', b'!', 0xB9, b'!']), // $01
    Entry::Chars(KC_VANILLA, [b'2', b'@', 0xB2, b'@']), // $02
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'3', b'#', 0xB3, b'#']), // $03
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'4', b'$', 0xA2, b'$']), // $04
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'5', b'%', 0xBC, b'%']), // $05
    Entry::Chars(KC_VANILLA, [b'6', b'^', 0xBD, b'^']), // $06
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'7', b'&', 0xBE, b'&']), // $07
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'8', b'*', 0xB7, b'*']), // $08
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'9', b'(', 0xAB, b'(']), // $09
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'0', b')', 0xBB, b')']), // $0A
    Entry::Chars(KC_VANILLA, *b"-_-_"), // $0B
    Entry::Chars(KCF_SHIFT, *b"=+=+"), // $0C
    Entry::Chars(KC_VANILLA, *b"\\|\\|"), // $0D
    Entry::Nop, // $0E
    Entry::Chars(KC_NOQUAL, [b'0', 0x00, 0x00, 0x00]), // $0F
    Entry::Chars(KC_VANILLA, [b'q', b'Q', 0xE5, 0xC5]), // $10
    Entry::Chars(KC_VANILLA, [b'w', b'W', 0xB0, 0xB0]), // $11
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"e\xe9\xe8\xeae\xeb"), Pair::Mod(b"E\xc9\xc8\xcaE\xcb"), Pair::Out(0xA9), Pair::Out(0xA9), Pair::Out(0x05), Pair::Out(0x05), Pair::Out(0x85), Pair::Out(0x85)]), // $12
    Entry::Chars(KC_VANILLA, [b'r', b'R', 0xAE, 0xAE]), // $13
    Entry::Chars(KC_VANILLA, [b't', b'T', 0xFE, 0xDE]), // $14
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"y\xfdyyy\xff"), Pair::Mod(b"Y\xddYYYY"), Pair::Out(0xA4), Pair::Out(0xA5), Pair::Out(0x19), Pair::Out(0x19), Pair::Out(0x99), Pair::Out(0x99)]), // $15
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"u\xfa\xf9\xfbu\xfc"), Pair::Mod(b"U\xda\xd9\xdbU\xdc"), Pair::Out(0xB5), Pair::Out(0xB5), Pair::Out(0x15), Pair::Out(0x15), Pair::Out(0x95), Pair::Out(0x95)]), // $16
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"i\xed\xec\xeei\xef"), Pair::Mod(b"I\xcd\xcc\xceI\xcf"), Pair::Out(0xA1), Pair::Out(0xA6), Pair::Out(0x09), Pair::Out(0x09), Pair::Out(0x89), Pair::Out(0x89)]), // $17
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"o\xf3\xf2\xf4\xf5\xf6"), Pair::Mod(b"O\xd3\xd2\xd4\xd5\xd6"), Pair::Out(0xF8), Pair::Out(0xD8), Pair::Out(0x0F), Pair::Out(0x0F), Pair::Out(0x8F), Pair::Out(0x8F)]), // $18
    Entry::Chars(KC_VANILLA, [b'p', b'P', 0xB6, 0xB6]), // $19
    Entry::Chars(KC_VANILLA, *b"[{[{"), // $1A
    Entry::Chars(KC_VANILLA, *b"]}]}"), // $1B
    Entry::Nop, // $1C
    Entry::Chars(KC_NOQUAL, [b'1', 0x00, 0x00, 0x00]), // $1D
    Entry::Chars(KC_NOQUAL, [b'2', 0x00, 0x00, 0x00]), // $1E
    Entry::Chars(KC_NOQUAL, [b'3', 0x00, 0x00, 0x00]), // $1F
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"a\xe1\xe0\xe2\xe3\xe4"), Pair::Mod(b"A\xc1\xc0\xc2\xc3\xc4"), Pair::Out(0xE6), Pair::Out(0xC6), Pair::Out(0x01), Pair::Out(0x01), Pair::Out(0x81), Pair::Out(0x81)]), // $20
    Entry::Chars(KC_VANILLA, [b's', b'S', 0xDF, 0xA7]), // $21
    Entry::Chars(KC_VANILLA, [b'd', b'D', 0xF0, 0xD0]), // $22
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Out(b'f'), Pair::Out(b'F'), Pair::Dead(1), Pair::Dead(1), Pair::Out(0x06), Pair::Out(0x06), Pair::Out(0x86), Pair::Out(0x86)]), // $23
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Out(b'g'), Pair::Out(b'G'), Pair::Dead(2), Pair::Dead(2), Pair::Out(0x07), Pair::Out(0x07), Pair::Out(0x87), Pair::Out(0x87)]), // $24
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Out(b'h'), Pair::Out(b'H'), Pair::Dead(3), Pair::Dead(3), Pair::Out(0x08), Pair::Out(0x08), Pair::Out(0x88), Pair::Out(0x88)]), // $25
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Out(b'j'), Pair::Out(b'J'), Pair::Dead(4), Pair::Dead(4), Pair::Out(0x0A), Pair::Out(0x0A), Pair::Out(0x8A), Pair::Out(0x8A)]), // $26
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Out(b'k'), Pair::Out(b'K'), Pair::Dead(5), Pair::Dead(5), Pair::Out(0x0B), Pair::Out(0x0B), Pair::Out(0x8B), Pair::Out(0x8B)]), // $27
    Entry::Chars(KC_VANILLA, [b'l', b'L', 0xA3, 0xA3]), // $28
    Entry::Chars(KCF_SHIFT, *b";:;:"), // $29
    Entry::Chars(KCF_SHIFT, *b"'\"'\""), // $2A
    Entry::Nop, // $2B
    Entry::Nop, // $2C
    Entry::Chars(KC_NOQUAL, [b'4', 0x00, 0x00, 0x00]), // $2D
    Entry::Chars(KC_NOQUAL, [b'5', 0x00, 0x00, 0x00]), // $2E
    Entry::Chars(KC_NOQUAL, [b'6', 0x00, 0x00, 0x00]), // $2F
    Entry::Chars(KCF_SHIFT | KCF_ALT, [b'<', b'>', 0xAB, 0xBB]), // $30
    Entry::Chars(KC_VANILLA, [b'z', b'Z', 0xB1, 0xAC]), // $31
    Entry::Chars(KC_VANILLA, [b'x', b'X', 0xD7, 0xF7]), // $32
    Entry::Chars(KC_VANILLA, [b'c', b'C', 0xE7, 0xC7]), // $33
    Entry::Chars(KC_VANILLA, [b'v', b'V', 0xAA, 0xAA]), // $34
    Entry::Chars(KC_VANILLA, [b'b', b'B', 0xBA, 0xBA]), // $35
    Entry::Dead(KCF_DEAD | KC_VANILLA, &[Pair::Mod(b"nnnn\xf1n"), Pair::Mod(b"NNNN\xd1N"), Pair::Out(0xAD), Pair::Out(0xAF), Pair::Out(0x0E), Pair::Out(0x0E), Pair::Out(0x8E), Pair::Out(0x8E)]), // $36
    Entry::Chars(KC_VANILLA, [b'm', b'M', 0xB8, 0xBF]), // $37
    Entry::Chars(KCF_SHIFT, *b",<,<"), // $38
    Entry::Chars(KCF_SHIFT, *b".>.>"), // $39
    Entry::Chars(KCF_SHIFT, *b"/?/?"), // $3A
    Entry::Nop, // $3B
    Entry::Chars(KC_NOQUAL, [b'.', 0x00, 0x00, 0x00]), // $3C
    Entry::Chars(KC_NOQUAL, [b'7', 0x00, 0x00, 0x00]), // $3D
    Entry::Chars(KC_NOQUAL, [b'8', 0x00, 0x00, 0x00]), // $3E
    Entry::Chars(KC_NOQUAL, [b'9', 0x00, 0x00, 0x00]), // $3F
    Entry::Dead(KCF_DEAD | KCF_ALT, &[Pair::Mod(b" \xb4`^~\xa8"), Pair::Out(0xA0)]), // $40
    Entry::Chars(KC_NOQUAL, [0x08, 0x00, 0x00, 0x00]), // $41
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x09", b"\x9bZ"]), // $42
    Entry::Chars(KC_NOQUAL, [0x0D, 0x00, 0x00, 0x00]), // $43
    Entry::Chars(KCF_CONTROL, [0x0D, 0x0A, 0x00, 0x00]), // $44
    Entry::Chars(KCF_ALT, [0x1B, 0x9B, 0x00, 0x00]), // $45
    Entry::Chars(KC_NOQUAL, [0x7F, 0x00, 0x00, 0x00]), // $46
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b40~", b"\x9b50~"]), // $47
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b41~", b"\x9b51~"]), // $48
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b42~", b"\x9b52~"]), // $49
    Entry::Chars(KC_NOQUAL, [b'-', 0x00, 0x00, 0x00]), // $4A
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b20~", b"\x9b30~"]), // $4B
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9bA", b"\x9bT"]), // $4C
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9bB", b"\x9bS"]), // $4D
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9bC", b"\x9b @"]), // $4E
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9bD", b"\x9b A"]), // $4F
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b0~", b"\x9b10~"]), // $50
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b1~", b"\x9b11~"]), // $51
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b2~", b"\x9b12~"]), // $52
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b3~", b"\x9b13~"]), // $53
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b4~", b"\x9b14~"]), // $54
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b5~", b"\x9b15~"]), // $55
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b6~", b"\x9b16~"]), // $56
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b7~", b"\x9b17~"]), // $57
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b8~", b"\x9b18~"]), // $58
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b9~", b"\x9b19~"]), // $59
    Entry::Chars(KC_NOQUAL, [b'(', 0x00, 0x00, 0x00]), // $5A
    Entry::Chars(KC_NOQUAL, [b')', 0x00, 0x00, 0x00]), // $5B
    Entry::Chars(KC_NOQUAL, [b'/', 0x00, 0x00, 0x00]), // $5C
    Entry::Chars(KC_NOQUAL, [b'*', 0x00, 0x00, 0x00]), // $5D
    Entry::Chars(KC_NOQUAL, [b'+', 0x00, 0x00, 0x00]), // $5E
    Entry::Strings(KCF_STRING, &[b"\x9b?~"]), // $5F
    Entry::Nop, // $60
    Entry::Nop, // $61
    Entry::Nop, // $62
    Entry::Nop, // $63
    Entry::Nop, // $64
    Entry::Nop, // $65
    Entry::Nop, // $66
    Entry::Nop, // $67
    Entry::Nop, // $68
    Entry::Nop, // $69
    Entry::Nop, // $6A
    Entry::Nop, // $6B
    Entry::Nop, // $6C
    Entry::Nop, // $6D
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b43~", b"\x9b53~"]), // $6E
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b21~", b"\x9b31~"]), // $6F
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b44~", b"\x9b54~"]), // $70
    Entry::Strings(KCF_STRING | KCF_SHIFT, &[b"\x9b45~", b"\x9b55~"]), // $71
    Entry::Nop, // $72
    Entry::Nop, // $73
    Entry::Nop, // $74
    Entry::Nop, // $75
    Entry::Nop, // $76
    Entry::Nop, // $77
    Entry::Nop, // $78
    Entry::Nop, // $79
    Entry::Nop, // $7A
    Entry::Nop, // $7B
    Entry::Nop, // $7C
    Entry::Nop, // $7D
    Entry::Nop, // $7E
    Entry::Nop, // $7F
];

/// `km_LoCapsable` then `km_HiCapsable`: one bit per raw code, code `$00`
/// in bit 0 of the first byte.
const DEFAULT_CAPSABLE: [u8; 16] = [
    0x00, 0x00, 0xFF, 0x03, 0xFF, 0x01, 0xFE, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// `km_LoRepeatable` then `km_HiRepeatable`, the same way.
const DEFAULT_REPEATABLE: [u8; 16] = [
    0xFF, 0xBF, 0xFF, 0xEF, 0xFF, 0xEF, 0xFF, 0xF7, 0x47, 0xFF, 0xFF, 0x7F, 0x00, 0x80, 0x00, 0x00,
];

/// Lays [`DEFAULT_KEYS`] out as a real `struct KeyMap` at `base`: the
/// structure, the type, entry, capsable and repeatable tables, then each
/// string or dead-key descriptor, every one addressed from `base`.
pub(crate) fn layout(base: u32) -> Vec<u8> {
    const TYPES: u32 = KEYMAP_SIZE;
    const MAP: u32 = TYPES + 0x80;
    const CAPS: u32 = MAP + 4 * 0x80;
    const REPEAT: u32 = CAPS + 16;
    const DESCRIPTORS: u32 = REPEAT + 16;
    let mut image = vec![0u8; DESCRIPTORS as usize];
    let put_u32 = |image: &mut Vec<u8>, at: u32, value: u32| {
        image[at as usize..at as usize + 4].copy_from_slice(&value.to_be_bytes());
    };
    for (field, table) in [
        (KM_LO_KEY_MAP_TYPES, TYPES),
        (KM_LO_KEY_MAP, MAP),
        (KM_LO_CAPSABLE, CAPS),
        (KM_LO_REPEATABLE, REPEAT),
        (KM_HI_KEY_MAP_TYPES, TYPES + 0x40),
        (KM_HI_KEY_MAP, MAP + 4 * 0x40),
        (KM_HI_CAPSABLE, CAPS + 8),
        (KM_HI_REPEATABLE, REPEAT + 8),
    ] {
        put_u32(&mut image, field, base + table);
    }
    image[CAPS as usize..CAPS as usize + 16].copy_from_slice(&DEFAULT_CAPSABLE);
    image[REPEAT as usize..REPEAT as usize + 16].copy_from_slice(&DEFAULT_REPEATABLE);
    for (code, entry) in DEFAULT_KEYS.iter().enumerate() {
        let (kind, value) = match entry {
            Entry::Nop => (KCF_NOP, 0),
            Entry::Chars(kind, [alone, q1, q2, q12]) => {
                (*kind, u32::from_be_bytes([*q12, *q2, *q1, *alone]))
            }
            Entry::Strings(kind, strings) => {
                let at = image.len();
                image.resize(at + 2 * strings.len(), 0);
                for (i, string) in strings.iter().enumerate() {
                    let offset = u8::try_from(image.len() - at).expect("descriptor reach");
                    image[at + 2 * i] = string.len() as u8;
                    image[at + 2 * i + 1] = offset;
                    image.extend_from_slice(string);
                }
                (*kind, base + at as u32)
            }
            Entry::Dead(kind, pairs) => {
                let at = image.len();
                image.resize(at + 2 * pairs.len(), 0);
                for (i, pair) in pairs.iter().enumerate() {
                    let (flag, byte) = match pair {
                        Pair::Out(byte) => (0, *byte),
                        Pair::Dead(index) => (DPF_DEAD, *index),
                        Pair::Mod(table) => {
                            let offset = u8::try_from(image.len() - at).expect("descriptor reach");
                            image.extend_from_slice(table);
                            (DPF_MOD, offset)
                        }
                    };
                    image[at + 2 * i] = flag;
                    image[at + 2 * i + 1] = byte;
                }
                (*kind, base + at as u32)
            }
        };
        image[(TYPES as usize) + code] = kind;
        put_u32(&mut image, MAP + 4 * code as u32, value);
    }
    image
}

/// A keymap laid out in host memory, from address 0: what a `NULL`
/// keymap means until `SetKeyMapDefault` names another.
pub(crate) struct KeyMapImage(Vec<u8>);

impl AddressSpace for KeyMapImage {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn read_u8(&self, addr: u32) -> u8 {
        self.0.get(addr as usize).copied().unwrap_or(0)
    }

    fn write_u8(&mut self, _addr: u32, _value: u8) {
        unreachable!("the host copy of the default keymap is never written")
    }
}

/// The default keymap host-side, at address 0.
pub(crate) static HOST_DEFAULT: LazyLock<KeyMapImage> = LazyLock::new(|| KeyMapImage(layout(0)));

/// A key event's fields, as `MapRawKey` reads them.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct KeyEvent {
    pub class: u8,
    pub code: u16,
    pub qualifier: u16,
    /// `ie_Prev1DownCode` and `ie_Prev1DownQual`.
    pub prev1: (u8, u8),
    /// `ie_Prev2DownCode` and `ie_Prev2DownQual`.
    pub prev2: (u8, u8),
}

impl KeyEvent {
    /// Reads the event at `addr` (its `ie_NextEvent` is not looked at).
    pub(crate) fn read<M: AddressSpace + ?Sized>(mem: &M, addr: u32) -> Self {
        Self {
            class: mem.read_u8(addr + IE_CLASS),
            code: mem.read_u16(addr + IE_CODE),
            qualifier: mem.read_u16(addr + IE_QUALIFIER),
            prev1: (
                mem.read_u8(addr + IE_PREV1_DOWN_CODE),
                mem.read_u8(addr + IE_PREV1_DOWN_QUAL),
            ),
            prev2: (
                mem.read_u8(addr + IE_PREV2_DOWN_CODE),
                mem.read_u8(addr + IE_PREV2_DOWN_QUAL),
            ),
        }
    }
}

/// The three qualifiers a keymap distinguishes.
#[derive(Debug, Clone, Copy)]
struct Qualifiers {
    shift: bool,
    alt: bool,
    ctrl: bool,
}

impl Qualifiers {
    /// Which entry of a key of type `kind` these pick: one bit per
    /// qualifier the type names, Shift lowest, then Alt, then Ctrl.
    fn index(self, kind: u8) -> u32 {
        let mut index = 0;
        let mut bit = 0;
        for (flag, on) in [
            (KCF_SHIFT, self.shift),
            (KCF_ALT, self.alt),
            (KCF_CONTROL, self.ctrl),
        ] {
            if kind & flag != 0 {
                if on {
                    index |= 1 << bit;
                }
                bit += 1;
            }
        }
        index
    }

    /// The `KCF_*` bits these are.
    fn kind_bits(self) -> u8 {
        u8::from(self.shift) * KCF_SHIFT
            + u8::from(self.alt) * KCF_ALT
            + u8::from(self.ctrl) * KCF_CONTROL
    }
}

/// `MapANSI`'s qualifier order (see the module docs), as `KCF_*` bits.
const ANSI_QUALIFIER_ORDER: [u8; 8] = [
    KC_NOQUAL,
    KCF_SHIFT,
    KCF_ALT,
    KCF_SHIFT | KCF_ALT,
    KCF_CONTROL,
    KCF_SHIFT | KCF_CONTROL,
    KCF_ALT | KCF_CONTROL,
    KC_VANILLA,
];

impl From<u8> for Qualifiers {
    fn from(bits: u8) -> Self {
        Self {
            shift: bits & KCF_SHIFT != 0,
            alt: bits & KCF_ALT != 0,
            ctrl: bits & KCF_CONTROL != 0,
        }
    }
}

/// A way `MapANSI` can type some bytes: the bytes, and the code/qualifier
/// pairs that give them.
type Candidate = (Vec<u8>, Vec<(u8, u8)>);

/// A `struct KeyMap` in some address space.
struct KeyMap<'a, M: ?Sized> {
    mem: &'a M,
    base: u32,
}

impl<M: AddressSpace + ?Sized> KeyMap<'_, M> {
    /// The low or high table field for `code`, and `code`'s index in it.
    fn table(&self, code: u8, lo: u32, hi: u32) -> (u32, u32) {
        if code < 0x40 {
            (self.mem.read_u32(self.base + lo), u32::from(code))
        } else {
            (self.mem.read_u32(self.base + hi), u32::from(code - 0x40))
        }
    }

    fn kind(&self, code: u8) -> u8 {
        let (types, i) = self.table(code, KM_LO_KEY_MAP_TYPES, KM_HI_KEY_MAP_TYPES);
        self.mem.read_u8(types + i)
    }

    fn entry(&self, code: u8) -> u32 {
        let (map, i) = self.table(code, KM_LO_KEY_MAP, KM_HI_KEY_MAP);
        self.mem.read_u32(map + 4 * i)
    }

    fn bit(&self, code: u8, lo: u32, hi: u32) -> bool {
        let (bits, i) = self.table(code, lo, hi);
        self.mem.read_u8(bits + i / 8) & (1 << (i % 8)) != 0
    }

    fn capsable(&self, code: u8) -> bool {
        self.bit(code, KM_LO_CAPSABLE, KM_HI_CAPSABLE)
    }

    fn repeatable(&self, code: u8) -> bool {
        self.bit(code, KM_LO_REPEATABLE, KM_HI_REPEATABLE)
    }

    /// The qualifiers in `qualifier` that count for `code`.
    fn qualifiers(&self, code: u8, qualifier: u16) -> Qualifiers {
        Qualifiers {
            shift: qualifier & IEQUALIFIER_SHIFT != 0
                || (qualifier & IEQUALIFIER_CAPSLOCK != 0 && self.capsable(code)),
            alt: qualifier & IEQUALIFIER_ALT != 0,
            ctrl: qualifier & IEQUALIFIER_CONTROL != 0,
        }
    }

    /// `code`'s type, or why it can't be read.
    fn checked_kind(&self, code: u8) -> Result<u8, String> {
        let kind = self.kind(code);
        if kind & KCF_NOP == 0 && kind & (KCF_STRING | KCF_DEAD) == KCF_STRING | KCF_DEAD {
            return Err(format!(
                "raw key {code:#04x} has key type {kind:#04x}, both KCF_STRING and KCF_DEAD"
            ));
        }
        Ok(kind)
    }

    /// The dead-key index `code` under `qualifier` gives, if it is a
    /// dead key there.
    fn dead_index(&self, (code, qualifier): (u8, u8)) -> Option<u8> {
        if code >= FIRST_SPECIAL_CODE {
            return None;
        }
        let kind = self.kind(code);
        if kind & (KCF_NOP | KCF_STRING | KCF_DEAD) != KCF_DEAD {
            return None;
        }
        let pair = self.entry(code) + 2 * self.qualifiers(code, u16::from(qualifier)).index(kind);
        (self.mem.read_u8(pair) & DPF_DEAD != 0).then(|| self.mem.read_u8(pair + 1))
    }

    /// What a `KC_VANILLA`-style plain entry gives under `q`.
    fn chars(&self, kind: u8, entry: u32, q: Qualifiers) -> u8 {
        let bytes = entry.to_be_bytes();
        let byte = |index: u32| bytes[3 - index as usize];
        if kind & KC_QUALIFIERS == KC_VANILLA && q.ctrl {
            // See the module docs: not the RKRM's rule.
            let mut ch = if q.shift { byte(1) } else { byte(0) };
            if ch & 0x40 == 0 {
                ch = byte(1);
            }
            ch &= 0x9F;
            if q.alt {
                ch |= 0x80;
            }
            return ch;
        }
        byte(q.index(kind))
    }

    /// `MapRawKey` of `event` (see the module docs).
    fn map_raw_key(&self, event: &KeyEvent) -> Result<Vec<u8>, String> {
        if event.class != IECLASS_RAWKEY || event.code > 0xFF {
            return Ok(Vec::new());
        }
        if event.code & IECODE_UP_PREFIX != 0 {
            let code = (event.code & !IECODE_UP_PREFIX) as u8;
            if code < FIRST_SPECIAL_CODE && self.kind(code) & (KCF_NOP | KCF_DOWNUP) == KCF_DOWNUP {
                return Err(format!(
                    "key-up of raw key {code:#04x}, whose type has KCF_DOWNUP: not implemented"
                ));
            }
            return Ok(Vec::new());
        }
        let code = event.code as u8;
        if code >= FIRST_SPECIAL_CODE {
            return Ok(Vec::new());
        }
        if event.qualifier & IEQUALIFIER_REPEAT != 0 && !self.repeatable(code) {
            return Ok(Vec::new());
        }
        let kind = self.checked_kind(code)?;
        if kind & KCF_NOP != 0 {
            return Ok(Vec::new());
        }
        let q = self.qualifiers(code, event.qualifier);
        let entry = self.entry(code);
        let at = entry + 2 * q.index(kind);
        Ok(if kind & KCF_STRING != 0 {
            let (len, offset) = (self.mem.read_u8(at), self.mem.read_u8(at + 1));
            (0..u32::from(len))
                .map(|i| self.mem.read_u8(entry + u32::from(offset) + i))
                .collect()
        } else if kind & KCF_DEAD != 0 {
            let (flag, byte) = (self.mem.read_u8(at), self.mem.read_u8(at + 1));
            if flag & DPF_DEAD != 0 {
                Vec::new()
            } else if flag & DPF_MOD != 0 {
                let index = match self.dead_index(event.prev1) {
                    None => 0,
                    Some(first) => {
                        // RKRM Libraries, "Double-Dead Keys": the most
                        // recent dead key's index times its factor, plus
                        // the earlier dead key's index if there is one.
                        let factor = first >> DP_2DFACSHIFT;
                        let index = first & DP_2DINDEXMASK;
                        match (factor, self.dead_index(event.prev2)) {
                            (0, _) => index,
                            (_, Some(second)) => index * factor + (second & DP_2DINDEXMASK),
                            (_, None) => index * factor,
                        }
                    }
                };
                vec![self.mem.read_u8(entry + u32::from(byte) + u32::from(index))]
            } else {
                vec![byte]
            }
        } else {
            vec![self.chars(kind, entry, q)]
        })
    }

    /// What `MapANSI` takes `code` under `q` to give by itself, if
    /// anything (see the module docs).
    fn ansi_single(&self, code: u8, q: Qualifiers) -> Option<Vec<u8>> {
        let kind = self.kind(code);
        if kind & KCF_NOP != 0 || q.kind_bits() & !kind & KC_QUALIFIERS != 0 {
            return None;
        }
        let entry = self.entry(code);
        let at = entry + 2 * q.index(kind);
        let (first, second) = (self.mem.read_u8(at), self.mem.read_u8(at + 1));
        match kind & (KCF_STRING | KCF_DEAD) {
            KCF_STRING => Some(
                (0..u32::from(first))
                    .map(|i| self.mem.read_u8(entry + u32::from(second) + i))
                    .collect(),
            )
            .filter(|s: &Vec<u8>| !s.is_empty()),
            KCF_DEAD if first & DPF_DEAD != 0 => None,
            KCF_DEAD if first & DPF_MOD != 0 => {
                Some(vec![self.mem.read_u8(entry + u32::from(second))])
            }
            KCF_DEAD => Some(vec![second]),
            _ if kind & KC_QUALIFIERS == KC_VANILLA && q.ctrl => {
                let ch = entry.to_be_bytes()[if q.shift { 2 } else { 3 }];
                (ch & 0x40 != 0).then(|| vec![(ch & 0x9F) | if q.alt { 0x80 } else { 0 }])
            }
            _ => Some(vec![self.chars(kind, entry, q)]),
        }
    }

    /// Every way `MapANSI` can type something, in the order it prefers
    /// them (see the module docs): `(bytes, pairs)`.
    fn ansi_candidates(&self) -> Vec<Candidate> {
        let pair = |code: u8, q: Qualifiers| {
            let mut bits = 0;
            if q.shift {
                bits |= IEQUALIFIER_LSHIFT;
            }
            if q.alt {
                bits |= IEQUALIFIER_LALT;
            }
            if q.ctrl {
                bits |= IEQUALIFIER_CONTROL as u8;
            }
            (code, bits)
        };
        let all = || {
            ANSI_QUALIFIER_ORDER.iter().flat_map(|&bits| {
                (0..FIRST_SPECIAL_CODE).map(move |code| (code, Qualifiers::from(bits)))
            })
        };
        let mut candidates: Vec<Candidate> = all()
            .filter_map(|(code, q)| Some((self.ansi_single(code, q)?, vec![pair(code, q)])))
            .collect();
        let dead_keys: Vec<((u8, u8), u8)> = all()
            .filter_map(|(code, q)| {
                let kind = self.kind(code);
                if kind & (KCF_NOP | KCF_STRING | KCF_DEAD) != KCF_DEAD
                    || q.kind_bits() & !kind & KC_QUALIFIERS != 0
                {
                    return None;
                }
                let at = self.entry(code) + 2 * q.index(kind);
                (self.mem.read_u8(at) & DPF_DEAD != 0)
                    .then(|| (pair(code, q), self.mem.read_u8(at + 1)))
            })
            .collect();
        for (code, q) in all() {
            let kind = self.kind(code);
            if kind & (KCF_NOP | KCF_STRING | KCF_DEAD) != KCF_DEAD
                || q.kind_bits() & !kind & KC_QUALIFIERS != 0
            {
                continue;
            }
            let entry = self.entry(code);
            let at = entry + 2 * q.index(kind);
            if self.mem.read_u8(at) & DPF_MOD == 0 {
                continue;
            }
            let table = entry + u32::from(self.mem.read_u8(at + 1));
            for &(dead, index) in &dead_keys {
                let byte = self.mem.read_u8(table + u32::from(index & DP_2DINDEXMASK));
                candidates.push((vec![byte], vec![dead, pair(code, q)]));
            }
        }
        // Stable: the enumeration order breaks the remaining ties.
        candidates.sort_by_key(|(bytes, pairs)| (std::cmp::Reverse(bytes.len()), pairs.len()));
        candidates
    }

    /// Whether any dead key here is the first of a double-dead pair.
    fn has_double_dead(&self) -> bool {
        (0..FIRST_SPECIAL_CODE).any(|code| {
            ANSI_QUALIFIER_ORDER.iter().any(|&bits| {
                self.dead_index((code, qualifier_byte(bits)))
                    .is_some_and(|i| i >> DP_2DFACSHIFT != 0)
            })
        })
    }
}

/// `KCF_*` qualifier bits as `ie_Qualifier`'s low byte.
fn qualifier_byte(bits: u8) -> u8 {
    let q = Qualifiers::from(bits);
    u8::from(q.shift) * IEQUALIFIER_LSHIFT
        + u8::from(q.alt) * IEQUALIFIER_LALT
        + u8::from(q.ctrl) * IEQUALIFIER_CONTROL as u8
}

/// `MapRawKey` of `event` over the keymap at `keymap` in `mem`: the
/// bytes it gives, or why volamos won't convert it.
pub(crate) fn map_raw_key<M: AddressSpace + ?Sized>(
    mem: &M,
    keymap: u32,
    event: &KeyEvent,
) -> Result<Vec<u8>, String> {
    KeyMap { mem, base: keymap }.map_raw_key(event)
}

/// What `MapANSI` makes of `text`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AnsiResult {
    /// All of it: these pairs.
    Mapped(Vec<(u8, u8)>),
    /// The pairs before a character whose own didn't fit in `room`.
    Overflow(Vec<(u8, u8)>),
    /// The pairs before a character no key gives.
    Unmappable(Vec<(u8, u8)>),
}

/// `MapANSI` of `text` with room for `room` pairs, over the keymap at
/// `keymap` in `mem` (see the module docs).
pub(crate) fn map_ansi<M: AddressSpace + ?Sized>(
    mem: &M,
    keymap: u32,
    text: &[u8],
    room: usize,
) -> Result<AnsiResult, String> {
    let keys = KeyMap { mem, base: keymap };
    if keys.has_double_dead() {
        return Err(
            "this keymap has double-dead keys: MapANSI over them is not implemented".into(),
        );
    }
    Ok(map_ansi_with(&keys.ansi_candidates(), text, room))
}

/// [`map_ansi`] over the default keymap host-side, whose candidates are
/// worked out once.
fn map_ansi_host_default(text: &[u8], room: usize) -> AnsiResult {
    static CANDIDATES: LazyLock<Vec<Candidate>> = LazyLock::new(|| {
        KeyMap {
            mem: &*HOST_DEFAULT,
            base: 0,
        }
        .ansi_candidates()
    });
    map_ansi_with(&CANDIDATES, text, room)
}

/// Greedy `MapANSI` of `text` over `candidates`, in preference order.
fn map_ansi_with(candidates: &[Candidate], text: &[u8], room: usize) -> AnsiResult {
    let mut pairs = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((bytes, these)) = candidates.iter().find(|(bytes, _)| rest.starts_with(bytes))
        else {
            return AnsiResult::Unmappable(pairs);
        };
        if pairs.len() + these.len() > room {
            return AnsiResult::Overflow(pairs);
        }
        pairs.extend_from_slice(these);
        rest = &rest[bytes.len()..];
    }
    AnsiResult::Mapped(pairs)
}

/// The bytes raw key `code` gives on the default keymap, unshifted or
/// with Shift: what the console's read stream carries for that key. For
/// [`crate::termin`]'s host-key mapping.
pub(crate) fn key_bytes(code: u8, shift: bool) -> &'static [u8] {
    static KEYS: LazyLock<Vec<[Vec<u8>; 2]>> = LazyLock::new(|| {
        (0..0x80u16)
            .map(|code| {
                [0, IEQUALIFIER_SHIFT].map(|qualifier| {
                    let event = KeyEvent {
                        class: IECLASS_RAWKEY,
                        code,
                        qualifier,
                        ..KeyEvent::default()
                    };
                    map_raw_key(&*HOST_DEFAULT, 0, &event)
                        .expect("the default keymap maps every key")
                })
            })
            .collect()
    });
    &KEYS[usize::from(code & 0x7F)][usize::from(shift)]
}

/// Which keymap a `NULL` `keyMap` means: the default until
/// `SetKeyMapDefault`, and where `AskKeyMapDefault` put the guest copy of
/// it. Shared by this library's handlers and `console.device`'s.
#[derive(Debug, Default)]
pub(crate) struct KeymapState {
    /// The keymap `SetKeyMapDefault` installed, if any.
    installed: Option<u32>,
    /// The guest copy of the ROM default, once `AskKeyMapDefault` made it.
    rom_copy: Option<u32>,
}

/// The keymap `keymap` names (`NULL` for the default), as a closure
/// argument: runs `f` over the right address space and base.
pub(crate) fn with_keymap<C: Cpu, R>(
    ctx: &HandlerContext<'_, C>,
    state: &KeymapState,
    keymap: u32,
    f: impl FnOnce(&dyn AddressSpace, u32) -> R,
) -> R {
    match (keymap, state.installed) {
        (0, None) => f(&*HOST_DEFAULT, 0),
        (0, Some(installed)) => f(&*ctx.mem, installed),
        (keymap, _) => f(&*ctx.mem, keymap),
    }
}

/// A failure of `handler`, as the call that hit it.
fn handler_failed(handler: &str, message: String) -> DispatchError {
    let lvo = KEYMAP_LVOS
        .iter()
        .find(|e| e.name == handler)
        .map_or(0, |e| e.lvo);
    DispatchError::HandlerFailed {
        library: KEYMAP_NAME.to_string(),
        lvo,
        handler_name: handler.to_string(),
        message,
    }
}

/// `MapRawKey` (`A0` = event, `A1` = buffer, `D1` = length, `A2` =
/// keymap). `D0` = the number of bytes written, or `-1` if they wouldn't
/// fit (nothing written then). See the module docs.
fn map_raw_key_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    state: &KeymapState,
) -> Result<(), DispatchError> {
    let fail = |message: String| handler_failed("MapRawKey", message);
    let event = ctx.cpu.address_register(AddressRegister(0));
    if event == 0 {
        return Err(fail("event is NULL".to_string()));
    }
    let event = KeyEvent::read(&*ctx.mem, event);
    let bytes = with_keymap(
        ctx,
        state,
        ctx.cpu.address_register(AddressRegister(2)),
        |mem, km| map_raw_key(mem, km, &event),
    )
    .map_err(fail)?;
    write_raw_key_result(ctx, &bytes, ctx.cpu.data_register(DataRegister(1)) as u16);
    Ok(())
}

/// Writes `bytes` to `A1` if they fit in `length` and sets `D0` to their
/// count, or to `-1` (writing nothing) if they don't: `MapRawKey`'s and
/// `RawKeyConvert`'s result.
pub(crate) fn write_raw_key_result<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    bytes: &[u8],
    length: u16,
) {
    let buffer = ctx.cpu.address_register(AddressRegister(1));
    let actual = if bytes.len() > usize::from(length) {
        -1
    } else {
        for (i, &byte) in bytes.iter().enumerate() {
            ctx.mem.write_u8(buffer + i as u32, byte);
        }
        bytes.len() as i32
    };
    ctx.cpu.set_data_register(DataRegister(0), actual as u32);
}

/// `MapANSI` (`A0` = string, `D0` = count, `A1` = buffer, `D1` = length
/// in pairs, `A2` = keymap). `D0` = the number of pairs, `0` if a
/// character can't be typed, `-1` if the pairs don't fit. See the module
/// docs.
fn map_ansi_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    state: &KeymapState,
) -> Result<(), DispatchError> {
    let fail = |message: String| handler_failed("MapANSI", message);
    let string = ctx.cpu.address_register(AddressRegister(0));
    let count = ctx.cpu.data_register(DataRegister(0)) as i32;
    let buffer = ctx.cpu.address_register(AddressRegister(1));
    let length = ctx.cpu.data_register(DataRegister(1)) as i32;
    if count < 0 || length < 0 {
        return Err(fail(format!(
            "count {count} or length {length} is negative: not implemented"
        )));
    }
    if u64::from(string) + count as u64 > ctx.mem.len() as u64 {
        return Err(fail(format!(
            "string {string:#010x} with count {count} runs past the end of memory"
        )));
    }
    let text: Vec<u8> = (0..count as u32)
        .map(|i| ctx.mem.read_u8(string + i))
        .collect();
    let keymap = ctx.cpu.address_register(AddressRegister(2));
    let result = if keymap == 0 && state.installed.is_none() {
        map_ansi_host_default(&text, length as usize)
    } else {
        with_keymap(ctx, state, keymap, |mem, km| {
            map_ansi(mem, km, &text, length as usize)
        })
        .map_err(fail)?
    };
    let (pairs, actual) = match result {
        AnsiResult::Mapped(pairs) => {
            let n = pairs.len() as i32;
            (pairs, n)
        }
        AnsiResult::Overflow(pairs) => (pairs, -1),
        AnsiResult::Unmappable(pairs) => (pairs, 0),
    };
    for (i, (code, qualifier)) in pairs.into_iter().enumerate() {
        ctx.mem.write_u8(buffer + 2 * i as u32, code);
        ctx.mem.write_u8(buffer + 2 * i as u32 + 1, qualifier);
    }
    ctx.cpu.set_data_register(DataRegister(0), actual as u32);
    Ok(())
}

/// `AskKeyMapDefault`: `D0` = the default keymap -- the one
/// `SetKeyMapDefault` installed, or the guest copy of the ROM's, made
/// the first time it is asked for.
fn ask_key_map_default_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    state: &mut KeymapState,
) -> Result<(), DispatchError> {
    let keymap = match (state.installed, state.rom_copy) {
        (Some(installed), _) => installed,
        (None, Some(copy)) => copy,
        (None, None) => {
            let size = HOST_DEFAULT.len() as u32;
            let base = ctx.heap.alloc(&mut *ctx.mem, size).map_err(|e| {
                handler_failed(
                    "AskKeyMapDefault",
                    format!("no memory for the default keymap: {e}"),
                )
            })?;
            for (i, byte) in layout(base).into_iter().enumerate() {
                ctx.mem.write_u8(base + i as u32, byte);
            }
            state.rom_copy = Some(base);
            base
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), keymap);
    Ok(())
}

/// `SetKeyMapDefault` (`A0` = keymap): the keymap a `NULL` `keyMap`
/// means from now on, here and in `RawKeyConvert`.
fn set_key_map_default_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    state: &mut KeymapState,
) -> Result<(), DispatchError> {
    let keymap = ctx.cpu.address_register(AddressRegister(0));
    if keymap == 0 {
        return Err(handler_failed(
            "SetKeyMapDefault",
            "keyMap is NULL: there would be no default keymap left".to_string(),
        ));
    }
    state.installed = Some(keymap);
    Ok(())
}

/// Registers `keymap.library`'s calls on [`KEYMAP_LIBRARY_BASE`] and
/// returns the state they share, for `console.device`'s
/// `RawKeyConvert`. Called from [`crate::dispatch::Runtime::new`].
pub(crate) fn register_keymap_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) -> Rc<RefCell<KeymapState>> {
    let state = Rc::new(RefCell::new(KeymapState::default()));
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            let state = Rc::clone(&state);
            table
                .register_by_name(
                    mem,
                    KEYMAP_LIBRARY_BASE,
                    KEYMAP_LVOS,
                    KEYMAP_NAME,
                    $name,
                    move |ctx: &mut HandlerContext<'_, C>| $handler(ctx, &mut state.borrow_mut()),
                )
                .unwrap_or_else(|e| panic!("{} should be in KEYMAP_LVOS: {e}", $name));
        };
    }
    reg!("SetKeyMapDefault", set_key_map_default_handler::<C>);
    reg!("AskKeyMapDefault", ask_key_map_default_handler::<C>);
    reg!("MapRawKey", map_raw_key_handler::<C>);
    reg!("MapANSI", map_ansi_handler::<C>);
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{EXEC_LIBRARY_BASE, Runtime, RuntimeError, StartConfig};
    use crate::memory::FlatMemory;
    use std::collections::HashMap;

    /// The probe's output on real Kickstart 3.1 (see the module docs).
    const KS31: &str = include_str!("../tests/data/keymap-ks31.txt");

    /// Every row of the probe, by label: `actual` and the bytes after it.
    fn measured() -> HashMap<&'static str, (i32, Vec<u8>)> {
        KS31.lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let label = fields.next()?;
                let actual: i32 = fields.next()?.parse().ok()?;
                let bytes = fields
                    .map(|b| u8::from_str_radix(b, 16).ok())
                    .collect::<Option<_>>()?;
                Some((label, (actual, bytes)))
            })
            .collect()
    }

    fn hex(field: &str) -> u16 {
        u16::from_str_radix(field, 16).unwrap()
    }

    fn key(code: u16, qualifier: u16) -> KeyEvent {
        KeyEvent {
            class: IECLASS_RAWKEY,
            code,
            qualifier,
            ..KeyEvent::default()
        }
    }

    fn default_map(event: &KeyEvent) -> Vec<u8> {
        map_raw_key(&*HOST_DEFAULT, 0, event).expect("the default keymap maps it")
    }

    /// What the row says MapRawKey wrote: its first `actual` bytes.
    fn written((actual, bytes): &(i32, Vec<u8>)) -> Vec<u8> {
        bytes[..usize::try_from(*actual).unwrap()].to_vec()
    }

    #[test]
    fn every_measured_map_raw_key_row_matches_kickstart_3_1() {
        let mut checked = 0;
        for (label, row) in measured() {
            let fields: Vec<&str> = label.split('/').collect();
            let event = match fields[..] {
                [k, q] if k.starts_with('k') && q.starts_with('q') => {
                    key(hex(&k[1..]), hex(&q[1..]))
                }
                [d, k, q] if d.starts_with('d') && k.starts_with('k') => KeyEvent {
                    prev1: (hex(&d[1..]) as u8, IEQUALIFIER_LALT),
                    ..key(hex(&k[1..]), hex(&q[1..]))
                },
                [dq] if dq.starts_with("dq") && dq.ends_with("-d23-e") => KeyEvent {
                    prev1: (0x23, hex(&dq[2..6]) as u8),
                    ..key(0x12, 0)
                },
                _ => continue,
            };
            assert_eq!(default_map(&event), written(&row), "{label}");
            checked += 1;
        }
        // 25 qualifier sets x 128 codes, 5 dead keys x 9 sets x 128, and
        // 25 dead-key qualifiers.
        assert_eq!(
            checked,
            25 * 0x80 + 5 * 9 * 0x80 + 25,
            "the whole probe table"
        );
    }

    #[test]
    fn the_older_raw_key_convert_probe_matches_too() {
        // Every k/d row of tools/rawkeyprobe's run that MapRawKey's
        // also has: the two calls are one decoder.
        let rows = measured();
        let older = include_str!("../tests/data/console-rawkeyconvert-ks31.txt");
        let mut shared = 0;
        for line in older
            .lines()
            .filter(|l| l.starts_with('k') || l.starts_with('d'))
        {
            let label = line.split(' ').next().unwrap();
            if let Some(row) = rows.get(label) {
                assert_eq!(
                    line,
                    format!(
                        "{label} {} {}",
                        row.0,
                        row.1
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                    .trim_end()
                );
                shared += 1;
            }
        }
        assert_eq!(shared, 0x80 * 30);
        assert!(
            KS31.lines().any(|l| l == "rkc-same 8985 rkc-differ 0"),
            "RawKeyConvert = MapRawKey on Kickstart 3.1"
        );
    }

    #[test]
    fn prev2_only_matters_for_a_double_dead_key() {
        let rows = measured();
        let e = |prev1, prev2| {
            default_map(&KeyEvent {
                prev1,
                prev2,
                ..key(0x12, 0)
            })
        };
        assert_eq!(e((0, 0), (0x23, 0x10)), written(&rows["prev2-d23-e"]));
        assert_eq!(
            e((0x24, 0x10), (0x23, 0x10)),
            written(&rows["prev2-d23-prev1-d24-e"])
        );
    }

    #[test]
    fn non_key_events_and_the_chain_give_what_kickstart_3_1_gives() {
        let rows = measured();
        assert_eq!(default_map(&key(0x0120, 0)), written(&rows["hi0120"]));
        assert_eq!(default_map(&key(0x20 | 0x80, 0)), written(&rows["up-a"]));
        assert_eq!(
            default_map(&KeyEvent {
                class: 0,
                ..key(0x20, 0)
            }),
            written(&rows["null-a"])
        );
        // ie_SubClass and ie_NextEvent aren't read: 'a' either way.
        assert_eq!(default_map(&key(0x20, 0)), written(&rows["subclass-a"]));
        assert_eq!(default_map(&key(0x20, 0)), written(&rows["chain-a-b"]));
    }

    fn ansi(text: &[u8], room: usize) -> (i32, Vec<u8>) {
        match map_ansi(&*HOST_DEFAULT, 0, text, room).expect("the default keymap") {
            AnsiResult::Mapped(p) => (
                p.len() as i32,
                p.into_iter().flat_map(|(c, q)| [c, q]).collect(),
            ),
            AnsiResult::Overflow(p) => (-1, p.into_iter().flat_map(|(c, q)| [c, q]).collect()),
            AnsiResult::Unmappable(p) => (0, p.into_iter().flat_map(|(c, q)| [c, q]).collect()),
        }
    }

    /// What the row says MapANSI wrote: the bytes before the first 0xEE
    /// pair (no pair the default keymap gives is $EE $EE).
    fn pairs_written(bytes: &[u8]) -> Vec<u8> {
        let end = bytes.chunks(2).take_while(|p| p != &[0xEE, 0xEE]).count();
        bytes[..2 * end].to_vec()
    }

    #[test]
    fn map_ansi_types_every_byte_as_kickstart_3_1_does() {
        let rows = measured();
        for byte in 0..=0xFFu8 {
            let (actual, bytes) = &rows[format!("a{byte:02x}").as_str()];
            assert_eq!(
                ansi(&[byte], 3),
                (*actual, pairs_written(bytes)),
                "byte {byte:#04x}"
            );
        }
    }

    #[test]
    fn map_ansi_strings_counts_and_room_match_kickstart_3_1() {
        let rows = measured();
        for (label, text, room) in [
            ("a-abc", &b"abc"[..], 8),
            ("a-abc-count2", b"ab", 8),
            ("a-abc-count0", b"", 8),
            ("a-abc-len2", b"abc", 2),
            ("a-abc-len0", b"abc", 0),
            ("a-e9-len1", b"\xe9", 1),
            ("a-e9x-len3", b"\xe9x", 3),
            ("a-xe9-len2", b"x\xe9", 2),
            ("a-a-nul-b", b"a\0b", 8),
            ("a-csi", b"\x9bA", 8),
            ("a-esc-bracket-A", b"\x1b[A", 8),
            ("a-crlf", b"\r\n", 8),
            ("a-unmappable-mid", b"a\x80b", 8),
        ] {
            let (actual, bytes) = &rows[label];
            assert_eq!(ansi(text, room), (*actual, pairs_written(bytes)), "{label}");
        }
    }

    #[test]
    fn map_ansi_reverses_map_raw_key_for_every_byte() {
        // The autodoc's own completeness check: MapANSI then MapRawKey.
        for byte in 0..=0xFFu8 {
            let AnsiResult::Mapped(pairs) = map_ansi(&*HOST_DEFAULT, 0, &[byte], 3).unwrap() else {
                panic!("{byte:#04x} unmapped");
            };
            let (&(code, qualifier), dead) = pairs.split_last().unwrap();
            let event = KeyEvent {
                prev1: dead.first().copied().unwrap_or((0, 0)),
                ..key(u16::from(code), u16::from(qualifier))
            };
            assert_eq!(default_map(&event), [byte], "byte {byte:#04x}");
        }
    }

    #[test]
    fn the_layout_is_a_real_struct_keymap_wherever_it_is_put() {
        let base = 0x1_0000;
        let mut mem = FlatMemory::new(0x2_0000);
        for (i, byte) in layout(base).into_iter().enumerate() {
            mem.write_u8(base + i as u32, byte);
        }
        // Each entry's type byte says what kind of entry it is.
        for (code, entry) in DEFAULT_KEYS.iter().enumerate() {
            let kind = KeyMap { mem: &mem, base }.kind(code as u8);
            let ok = match entry {
                Entry::Nop => kind == KCF_NOP,
                Entry::Chars(k, _) => *k == kind && kind & (KCF_STRING | KCF_DEAD | KCF_NOP) == 0,
                Entry::Strings(k, s) => {
                    *k == kind && kind & KCF_STRING != 0 && s.len() == 1 << (kind & 7).count_ones()
                }
                Entry::Dead(k, p) => {
                    *k == kind && kind & KCF_DEAD != 0 && p.len() == 1 << (kind & 7).count_ones()
                }
            };
            assert!(ok, "raw key {code:#04x}: type {kind:#04x}");
        }
        // And reads the same at any base.
        for code in 0..0x80 {
            for qualifier in [0, 1, 4, 8, 9, 0x10, 0x11, 0x18, 0x200] {
                let event = key(code, qualifier);
                assert_eq!(
                    map_raw_key(&mem, base, &event).unwrap(),
                    default_map(&event)
                );
            }
        }
    }

    #[test]
    fn key_bytes_are_the_default_keymaps_plain_and_shifted_bytes() {
        assert_eq!(key_bytes(0x20, false), b"a");
        assert_eq!(key_bytes(0x20, true), b"A");
        assert_eq!(key_bytes(0x50, false), b"\x9b0~");
        assert_eq!(key_bytes(0x4C, true), b"\x9bT");
    }

    #[test]
    fn what_the_default_keymap_never_has_fails_loudly() {
        let base = 0x1_0000;
        let mut mem = FlatMemory::new(0x2_0000);
        for (i, byte) in layout(base).into_iter().enumerate() {
            mem.write_u8(base + i as u32, byte);
        }
        let types = mem.read_u32(base + KM_LO_KEY_MAP_TYPES);
        // 'a' as KCF_DOWNUP: its key-up is not implemented.
        mem.write_u8(types + 0x20, KC_VANILLA | KCF_DOWNUP);
        let err = map_raw_key(&mem, base, &key(0x20 | 0x80, 0)).unwrap_err();
        assert!(err.contains("KCF_DOWNUP"), "{err}");
        // Both KCF_STRING and KCF_DEAD.
        mem.write_u8(types + 0x20, KCF_STRING | KCF_DEAD);
        let err = map_raw_key(&mem, base, &key(0x20, 0)).unwrap_err();
        assert!(err.contains("both KCF_STRING and KCF_DEAD"), "{err}");
    }

    /// The default keymap at `base`, with Alt+F made a double-dead key
    /// (index 1, factor 6) and 'e' ($12) given an 18-entry table of its
    /// own whose entry `i` is `0x40 + i`: three rows of six, as the RKRM
    /// describes for one double-dead key type.
    fn double_dead_keymap(base: u32) -> FlatMemory {
        let mut mem = FlatMemory::new(0x2_0000);
        let image = layout(base);
        for (i, byte) in image.iter().enumerate() {
            mem.write_u8(base + i as u32, *byte);
        }
        let keys = KeyMap { mem: &mem, base };
        let f_alt = keys.entry(0x23) + 2 * 2;
        let map = mem.read_u32(base + KM_LO_KEY_MAP);
        mem.write_u8(f_alt + 1, (6 << DP_2DFACSHIFT) | 1);
        // 'e' is KCF_DEAD | KC_VANILLA: eight pairs, all DPF_MOD to the
        // table right after them.
        let descriptor = base + image.len() as u32;
        for i in 0..8 {
            mem.write_u8(descriptor + 2 * i, DPF_MOD);
            mem.write_u8(descriptor + 2 * i + 1, 16);
        }
        for i in 0..18 {
            mem.write_u8(descriptor + 16 + i, 0x40 + i as u8);
        }
        mem.write_u32(map + 4 * 0x12, descriptor);
        mem
    }

    #[test]
    fn a_double_dead_index_combines_both_prefixes_as_the_rkrm_describes() {
        // RKRM Libraries, "Double-Dead Keys": the most recent dead key's
        // index times its factor, plus the earlier one's index.
        let base = 0x1_0000;
        let mem = double_dead_keymap(base);
        let e = |prev1, prev2| {
            let event = KeyEvent {
                prev1,
                prev2,
                ..key(0x12, 0)
            };
            map_raw_key(&mem, base, &event).unwrap()
        };
        // Alt+G (index 2) then Alt+F: 1 * 6 + 2.
        assert_eq!(
            e((0x23, IEQUALIFIER_LALT), (0x24, IEQUALIFIER_LALT)),
            [0x48]
        );
        // Alt+F alone: "this product is used as the final index".
        assert_eq!(e((0x23, IEQUALIFIER_LALT), (0, 0)), [0x46]);
        // An ordinary dead key: just its index.
        assert_eq!(e((0x24, IEQUALIFIER_LALT), (0, 0)), [0x42]);
        // And MapANSI refuses such a keymap rather than guess.
        let err = map_ansi(&mem, base, b"a", 4).unwrap_err();
        assert!(err.contains("double-dead"), "{err}");
    }

    // --- the library through real trap dispatch ---

    const NAME: u32 = 0x1_8000;
    const EVENT: u32 = 0x1_8200;
    const BUF: u32 = 0x1_8300;
    const TEXT: u32 = 0x1_8380;
    const RES: u32 = 0x1_8400;
    const CONSOLE_NAME: u32 = 0x1_8040;
    const IOREQ: u32 = 0x1_8500;

    fn move_a(words: &mut Vec<u16>, n: u16, imm: u32) {
        words.extend([0x207C | (n << 9), (imm >> 16) as u16, imm as u16]);
    }
    fn move_d(words: &mut Vec<u16>, n: u16, imm: u32) {
        words.extend([0x203C | (n << 9), (imm >> 16) as u16, imm as u16]);
    }
    /// `move.l d0,RES+4*slot`.
    fn save_d0(words: &mut Vec<u16>, slot: u32) {
        let at = RES + 4 * slot;
        words.extend([0x23C0, (at >> 16) as u16, at as u16]);
    }

    /// `OpenLibrary("keymap.library", 0)` into A6, then `calls`, then rts.
    fn program(calls: impl FnOnce(&mut Vec<u16>)) -> Vec<u16> {
        let mut w = Vec::new();
        move_a(&mut w, 6, EXEC_LIBRARY_BASE);
        move_a(&mut w, 1, NAME);
        move_d(&mut w, 0, 0);
        w.extend([0x4EAE, (-552i16) as u16]); // OpenLibrary
        save_d0(&mut w, 0);
        w.extend([0x2C40]); // movea.l d0,a6
        calls(&mut w);
        w.extend([0x7000, 0x4E75]); // moveq #0,d0; rts
        w
    }

    fn jsr(w: &mut Vec<u16>, name: &str) {
        let lvo = KEYMAP_LVOS.iter().find(|e| e.name == name).unwrap().lvo;
        w.extend([0x4EAE, lvo as i16 as u16]);
    }

    fn map_raw_key_call(w: &mut Vec<u16>, length: u32, keymap: u32, slot: u32) {
        move_a(w, 0, EVENT);
        move_a(w, 1, BUF);
        move_d(w, 1, length);
        move_a(w, 2, keymap);
        jsr(w, "MapRawKey");
        save_d0(w, slot);
    }

    fn run(
        words: &[u16],
        code: u16,
        qualifier: u16,
    ) -> (Result<i32, RuntimeError>, Runtime<M68kCpu>) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        for (i, &w) in words.iter().enumerate() {
            mem.write_u16(entry + 2 * i as u32, w);
        }
        crate::guestmem::write_c_string(&mut mem, NAME, b"keymap.library");
        crate::guestmem::write_c_string(&mut mem, CONSOLE_NAME, b"console.device");
        mem.write_u8(EVENT + IE_CLASS, IECLASS_RAWKEY);
        mem.write_u16(EVENT + IE_CODE, code);
        mem.write_u16(EVENT + IE_QUALIFIER, qualifier);
        for i in 0..0x40 {
            mem.write_u8(BUF + i, 0xEE);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                ..StartConfig::default()
            },
        );
        let result = rt.run(&mut Vec::new(), None);
        (result, rt)
    }

    fn res(rt: &Runtime<M68kCpu>, slot: u32) -> u32 {
        rt.memory().read_u32(RES + 4 * slot)
    }

    fn buf(rt: &Runtime<M68kCpu>, n: u32) -> Vec<u8> {
        (0..n).map(|i| rt.memory().read_u8(BUF + i)).collect()
    }

    #[test]
    fn keymap_library_opens_and_maps_a_raw_key() {
        let (result, rt) = run(&program(|w| map_raw_key_call(w, 64, 0, 1)), 0x20, 0x0001);
        result.unwrap();
        assert_eq!(res(&rt, 0), KEYMAP_LIBRARY_BASE, "OpenLibrary");
        assert_eq!(res(&rt, 1), 1);
        assert_eq!(buf(&rt, 2), b"A\xee");
    }

    #[test]
    fn map_raw_key_takes_length_as_an_unsigned_word() {
        // As measured: -1 lets 'a' through; F1's three bytes don't fit in
        // two, and nothing is written.
        let (result, rt) = run(&program(|w| map_raw_key_call(w, u32::MAX, 0, 1)), 0x20, 0);
        result.unwrap();
        assert_eq!((res(&rt, 1), buf(&rt, 2)), (1, b"a\xee".to_vec()));
        let (result, rt) = run(&program(|w| map_raw_key_call(w, 2, 0, 1)), 0x50, 0);
        result.unwrap();
        assert_eq!((res(&rt, 1), buf(&rt, 3)), (u32::MAX, vec![0xEE; 3]));
    }

    #[test]
    fn ask_key_map_default_gives_one_lasting_real_keymap() {
        let (result, rt) = run(
            &program(|w| {
                jsr(w, "AskKeyMapDefault");
                save_d0(w, 1);
                jsr(w, "AskKeyMapDefault");
                save_d0(w, 2);
                // MapRawKey with that keymap passed explicitly.
                w.extend([0x2479, ((RES + 4) >> 16) as u16, (RES + 4) as u16]); // movea.l RES+4,a2
                move_a(w, 0, EVENT);
                move_a(w, 1, BUF);
                move_d(w, 1, 64);
                jsr(w, "MapRawKey");
                save_d0(w, 3);
            }),
            0x12,
            0x0001,
        );
        result.unwrap();
        let keymap = res(&rt, 1);
        assert_ne!(keymap, 0);
        assert_eq!(res(&rt, 2), keymap, "the same copy both times");
        assert_eq!((res(&rt, 3), buf(&rt, 2)), (1, b"E\xee".to_vec()));
        // It reads like the host copy everywhere.
        for code in 0..0x80 {
            let event = key(code, 0x0011);
            assert_eq!(
                map_raw_key(rt.memory(), keymap, &event).unwrap(),
                default_map(&event)
            );
        }
    }

    #[test]
    fn set_key_map_default_changes_what_null_means_for_raw_key_convert_too() {
        // AskKeyMapDefault's copy, with 'a' ($20) made a plain 'Z', set as
        // the default; then MapRawKey(NULL) and console.device's
        // RawKeyConvert(NULL) both see it.
        let (result, rt) = run(
            &program(|w| {
                jsr(w, "AskKeyMapDefault");
                w.extend([0x2040]); // movea.l d0,a0
                w.extend([0x2268, 0x0000]); // movea.l 0(a0),a1 (km_LoKeyMapTypes)
                w.extend([0x137C, 0x0000, 0x0020]); // move.b #0,$20(a1)
                w.extend([0x2268, 0x0004]); // movea.l 4(a0),a1 (km_LoKeyMap)
                w.extend([0x237C, 0x0000, 0x005A, 0x0080]); // move.l #'Z',$80(a1)
                jsr(w, "SetKeyMapDefault");
                map_raw_key_call(w, 64, 0, 1);
                // RawKeyConvert through console.device's library unit.
                w.extend([0x2C79, (EXEC_BASE_PTR >> 16) as u16, EXEC_BASE_PTR as u16]); // movea.l 4,a6
                move_a(w, 0, CONSOLE_NAME);
                move_d(w, 0, u32::MAX);
                move_a(w, 1, IOREQ);
                move_d(w, 1, 0);
                w.extend([0x4EAE, (-444i16) as u16]); // OpenDevice
                let io_device = IOREQ + crate::exectask::IO_DEVICE_OFFSET;
                w.extend([0x2C79, (io_device >> 16) as u16, io_device as u16]);
                move_a(w, 0, EVENT);
                move_a(w, 1, BUF + 8);
                move_d(w, 1, 64);
                move_a(w, 2, 0);
                w.extend([0x4EAE, (-48i16) as u16]); // RawKeyConvert
                save_d0(w, 2);
            }),
            0x20,
            0,
        );
        result.unwrap();
        assert_eq!((res(&rt, 1), buf(&rt, 1)), (1, b"Z".to_vec()), "MapRawKey");
        assert_eq!(
            (res(&rt, 2), rt.memory().read_u8(BUF + 8)),
            (1, b'Z'),
            "RawKeyConvert"
        );
    }

    const EXEC_BASE_PTR: u32 = 4;

    #[test]
    fn map_ansi_writes_pairs_and_reports_overflow() {
        let call = |w: &mut Vec<u16>, count: u32, length: u32, slot: u32| {
            move_a(w, 0, TEXT);
            move_d(w, 0, count);
            move_a(w, 1, BUF);
            move_d(w, 1, length);
            move_a(w, 2, 0);
            jsr(w, "MapANSI");
            save_d0(w, slot);
        };
        let setup = |text: &[u8]| {
            let mut w = program(|w| call(w, text.len() as u32, 8, 1));
            // Write the text with move.b #imm,abs.l before the call.
            let mut init = Vec::new();
            for (i, &b) in text.iter().enumerate() {
                let at = TEXT + i as u32;
                init.extend([0x13FC, u16::from(b), (at >> 16) as u16, at as u16]);
            }
            w.splice(0..0, init);
            w
        };
        let (result, rt) = run(&setup(b"\xe9x"), 0, 0);
        result.unwrap();
        assert_eq!(res(&rt, 1), 3);
        assert_eq!(buf(&rt, 7), [0x23, 0x10, 0x12, 0x00, 0x32, 0x00, 0xEE]);
        // Two NULs (Ctrl+`) with room for one pair: -1, the first written.
        let (result, rt) = run(&program(|w| call(w, 2, 1, 1)), 0, 0);
        result.unwrap();
        assert_eq!(res(&rt, 1), u32::MAX);
        assert_eq!(buf(&rt, 4), [0x00, 0x08, 0xEE, 0xEE]);
    }

    #[test]
    fn set_key_map_default_null_and_negative_map_ansi_counts_fail_loudly() {
        let fails = |words: Vec<u16>, handler: &str| match run(&words, 0, 0).0 {
            Err(RuntimeError::Dispatch(DispatchError::HandlerFailed { handler_name, .. })) => {
                assert_eq!(handler_name, handler);
            }
            other => panic!("expected {handler} to fail, got {other:?}"),
        };
        fails(
            program(|w| {
                move_a(w, 0, 0);
                jsr(w, "SetKeyMapDefault");
            }),
            "SetKeyMapDefault",
        );
        fails(
            program(|w| {
                move_a(w, 0, TEXT);
                move_d(w, 0, u32::MAX);
                move_a(w, 1, BUF);
                move_d(w, 1, 8);
                move_a(w, 2, 0);
                jsr(w, "MapANSI");
            }),
            "MapANSI",
        );
        // A count reaching past the end of memory fails before reading it.
        fails(
            program(|w| {
                move_a(w, 0, TEXT);
                move_d(w, 0, 0x7FFF_0000);
                move_a(w, 1, BUF);
                move_d(w, 1, 8);
                move_a(w, 2, 0);
                jsr(w, "MapANSI");
            }),
            "MapANSI",
        );
    }

    #[test]
    fn the_cached_default_candidates_map_like_the_generic_search() {
        for text in [&b"abc"[..], b"\x9bA\xe9\r\n", b"\x1e*"] {
            for room in [0, 1, 2, 8] {
                assert_eq!(
                    map_ansi_host_default(text, room),
                    map_ansi(&*HOST_DEFAULT, 0, text, room).unwrap()
                );
            }
        }
    }
}
