# SAS/C Debug Information

What SAS/C 6.x writes into an executable's `HUNK_DEBUG` blocks, how volamos
uses it, and how to debug a SAS/C program with source lines under
[`--gdbserver`](CLI-Reference.md#-gdbserver-addrport).

The `LINE` block is documented in the RKRM (AmigaDOS, *Hunk Debug
Syntax*). The `SRC6` block, which carries the functions, parameters and
locals, **is not documented anywhere public that we could find**. What is
below was reverse engineered from SAS/C 6.58's output, with SAS's own
`dumpobj -d` (V6.50) as the oracle, and is the work of this project: if you
know a primary source, please say so in
[issue #493](https://github.com/sidick/volamos/issues/493).

## Debugging a SAS/C program in gdb

The `m68k-amigaos-gdb` of m68k-amigaos-gcc reads gcc's stabs and not these
blocks, so volamos gives gdb what it needs itself: `--gdbserver` builds an
ELF with DWARF line numbers from the `LINE` blocks and serves it over the
debugging connection, and gdb needs no file and no script. Compile with
`DEBUG=LINE` or more, link with `ADDSYM` and without `NODEBUG`, and give
volamos the volume the source was built on, which gdb opens from the host:

```console
$ sc prog.c DEBUG=LINE
$ slink LIB:c.o prog.o TO prog LIB LIB:sc.lib LIB:amiga.lib ADDSYM
$ volamos -V WORK:/home/me/src --gdbserver 2345 prog
```

```console
$ m68k-amigaos-gdb
(gdb) target remote :2345
Reading symbols from target:/volamos/program.elf...
(gdb) break prog.c:11
(gdb) continue
(gdb) next
(gdb) list
```

Breakpoints by line and by function (SAS/C's `_main` is `main` to gdb),
`step`, `next`, `backtrace` and `list` work. Compiled with `DEBUG=SYMBOL` or
`FULL` the `SRC6` block adds more, and the functions that block describes,
static ones too (`triple` below is `static`, so it has no `HUNK_SYMBOL`),
come with their parameters and locals:

```console
(gdb) break triple
Breakpoint 1 at 0x3ca4: file prog.c, line 2.
(gdb) continue
Breakpoint 1, triple (n=0) at prog.c:2
(gdb) info locals
r = 0
(gdb) bt
#0  triple (n=0) at prog.c:2
#1  0x00003ce2 in main () at prog.c:11
(gdb) up
(gdb) info locals
i = 0
total = 0
```

`print`, `info args`, `info locals`, `up`/`down` and `finish` work, with the
basic types, `void` pointers, pointers and arrays to any depth (`char **argv`,
`char *a[3]`, `int m[2][3]`), pointers to functions, structures, unions,
bit-fields and enumerations, with their members, and typedefs of all of
these. A member may itself be any of them, an array or a union, say:

```console
(gdb) print *r
$1 = {arr = {4, 5, 6, 7}, name = "ab\000\000\000\000\000", m = 7,
  un = {i = 16909060, c = "\001\002\003\004"}, bf = {a = 5, b = 17, c = -3},
  col = GREEN, fn = 0x3cd0 <bump>, data = 0x9fff98, words = 0x9fff90}
(gdb) print *r->words@2
$2 = {0x4fb8 "ab", 0x4fbc "cd"}
```

File-scope variables, the globals and the `static`s, work too, and so do the
`static`s declared in a function (`print initialized`, `set var calls = 7`,
`info locals` in a function with a `static seen`): see
[File-scope variables](#file-scope-variables) below.

**Not covered:** the parameters of a function type (SAS/C does not record
them: gdb sees `int (*)()`), variables that move between registers in
optimised code, and the `static`s declared in the functions of a code hunk after
the first. A variable of a type that is not covered is
left out, not shown wrongly. The stack frame has one more limit, described
under [The stack frame](#the-stack-frame).

The format below was reverse engineered with `dumpobj -d` as the oracle, and
the real SAS/C 6.58 blocks in the decoder's tests are the evidence for the
layouts. The first working prototype, a Python converter with a gdb script,
is in the draft [pull request #494](https://github.com/sidick/volamos/pull/494).

## The blocks

A `HUNK_DEBUG` is `$000003F1`, a size in longwords and a payload whose first
longword is a base offset (added by the linker to the module's offsets). SAS/C
puts a four-letter tag next; the ones it writes:

| Tag | Content |
| --- | --- |
| `LINE` | file name, then `(line, offset)` pairs: see below |
| `SRC6` | symbolic information, `DEBUG=SYMBOL` and above: see below |
| `HEAD` | a directory of the module's other debug blocks (`HEADDBGV01`) |
| `OPTS` | the compiler options (`sizeof(int)`, library code, math) |

A `LINE` block is the tag, the file name's length in longwords and the name,
then pairs of longwords. Each word is **a dummy byte and a 24-bit value**
(RKRM): mask the top byte. A SAS/C 6.50+ module can also carry a `LINE`
block with a zero base and zero first offsets (for a file named `c`, say),
which tools skip (FindHit does).

## The SRC6 block

All values are big-endian. After the base offset and the tag `SRC6`:

| Field | Size | |
| --- | --- | --- |
| code size | u32 | of the module |
| symbol area size | u32 | |
| name length | u32 | of the source file name, padded to a longword |
| name | | the file name as the compiler saw it |
| symbol area | | `symbol area size` bytes: the rest |

All the offsets below are **relative to the start of the symbol area**.

### Header, 20 bytes

| Offset | Size | |
| --- | --- | --- |
| 0 | u32 | offset of the GIH |
| 4 | u32 | offset of the string table |
| 8 | u32 | length of the string table |
| 12 | 8 | `ver6.00` and a NUL |

The string table is NUL-terminated names, starting with an empty one, so an
offset of 0 means "no name". It holds every name in the module in order of
appearance: typedefs, struct tags and members, globals, then the functions,
parameters and locals.

### GIH (global info header)

| Size | |
| --- | --- |
| u8 | mask: bit 0 FUNC, 1 TAGS, 2 TDEFS, 3 STATS, 4 EXTS, 5 PPS |
| u16 | the number of functions, if bit 0 is set |
| u32 each | the offset of that list, for each of bits 1 to 5 that is set, in bit order |

The function map follows immediately: one **FMAP** per function.

### FMAP, 7 bytes (11 for a function with blocks)

| Size | |
| --- | --- |
| u8 | bit `0x80`: the function has blocks; the other seven bits: last line − first line |
| u32 | offset of the function's FUNC record |
| u32 | *only if the first byte has `0x80`*: the offset of the function's **last** BLK (see [BLK](#blk-blocks)) |
| u16 | first line |

The FMAPs follow one another, so a reader that steps through them 7 bytes at a
time is lost at the first function that has a block, and finds the next
functions at the wrong places.

### FUNC, 26 bytes

| Offset | Size | |
| --- | --- | --- |
| 0 | u16 | what follows the record, each a chain of records, in this order: `0x08` parameters, `0x10` TAGs, `0x20` typedefs, `0x40` `static`s, `0x80` locals |
| 2 | u16 | not yet understood (0 in every sample, see below) |
| 4 | u16 | name (offset into the string table) |
| 6 | u32 | attr: the low byte is the type the function **returns** (`02` for `int`, `05` for `double`, `07` for `void`); the rest are flags, below |
| 10 | u32 | the function's code offset in the module |
| 14 | u16 | not yet understood (0 in every sample) |
| 16 | u16 | `afstrt` (dumpobj's name): the bytes of stack the function uses below its return address, the stack locals and the saved registers together (16 for four saved registers, 68 for 68 bytes of locals, 16 for 8 of each). Saved FP registers count 12 bytes each |
| 18 | u16 | not yet understood (0 in every sample) |
| 20 | u16 | `prmsiz`: bytes of parameters, 4 for each (`int f(int a, char **v)` has 8) |
| 22 | u16 | registers saved: bit *n* is D0-D7, A0-A7 as 0-15 |
| 24 | u16 | FP registers saved: bit *n* is FP*n* (`0x00c0` for FP6 and FP7, with `CPU=68030 MATH=68881`) |

The flags of the attr (above the return type in the low byte):

| attr | |
| --- | --- |
| `0x10000000` | external (`0x11200002`); a `static` function has `0x01200002` |
| `0x00200000` | always set |
| `0x00080000` | `__stdargs` (and `...`) |
| `0x00400000` | `__regargs` (together with `0x00080000`) |
| `0x00000800` | `__saveds` |
| `0x00000100` | `__interrupt` |
| `0x00000010` | `__asm` (parameters in the registers the declaration names) |

None of these was needed to read the variables, but they mean what they say:
the compiler's `scdebug.library` (the debug generator) builds them from the
function's declaration. The three fields marked "not yet understood" were
**zero in every function compiled**, with `__saveds`, `__interrupt`,
`__asm`, `__regargs`, `...`, FP code, local typedefs and structures, nested
blocks, `static`s, and a prototype with `void`, and are most likely reserved.

The chains follow as **ID** records (and TAGs and their members), each ending
at the first record without the "next" flag. Read them in that order: a
function with a `static`, or with a structure, union, enumeration or typedef of
its own, has chains between the parameters and the locals, and taking the first
chain after the parameters for the locals shows the wrong variables. The TAGs
are followed by their members or enumerators, as in the global list, and the
typedefs are IDs. A variable that uses one of them refers to it by offset, as
usual, so what matters is knowing how long each chain is.

The `static`s are IDs like the file-scope ones (see
[File-scope variables](#file-scope-variables)): their last field is an offset in
the module's data or BSS, not on the stack. The compiler also adds a `static`
for each local aggregate that is initialised (`struct pt p = { 1, 2 };`): a
template, named `?_s_p`, that `p` is copied from. It is not a variable of the
program, and is left out.

### BLK: blocks

A block (`{ ... }` with variables of its own, declared inside a function) is
a `BLK`. It is not in the function's chains: the FMAP gives the function's
**last** block, and each block links back to the one before it at its level,
so a reader finds the blocks from the last to the first.

| Size | |
| --- | --- |
| u8 | flags: `0x10` the block has variables, `0x20` a link to the block before it follows, `0x40` a link to the last block inside it follows |
| u32 | the offset of the block's variables: a chain of IDs, as the function's locals (like every offset in the area, a `u32`: the first two of its bytes looked like a separate field of zeros while the area was small) |
| u32 | *if `0x40`*: the offset of the last block inside this one |
| u32 | *if `0x20`*: the offset of the block before this one, at the same level |
| u16 | first line |
| u16 | last line |

The record is 9, 13 or 17 bytes. The link to the block inside comes first and
the one to the block before second, although `dumpobj` prints them the other
way (the bytes are the authority: its output also leaves a block out,
one of the blocks it names as inside another).

The block's range is in **source lines**, not addresses: the code of the
block is that of the instructions with those lines in the `LINE` table, from
the first to the one before the next line outside it, which is how volamos
gives gdb a range for it. Two blocks may declare variables with the same
name, and the innermost one is the one gdb shows while the pc is in it. The
range is a good guess and not exact: a `for` loop's condition and increment
can be compiled after its body, with the loop's line. A block with no code
of its own (no instruction has any of its lines) has its variables left out,
as they are never live, and the blocks inside it are shown in the one around
it.

### ID, 13 bytes (plus 4 for a structure or typedef, plus CTX records for deeper pointers and arrays)

| Offset | Size | |
| --- | --- | --- |
| 0 | u8 | flags: `0x02` next, `0x04` structure, `0x08` "aggrn", `0x10` pointer, `0x20` context (CTX records follow), `0x40` typedef |
| 1 | u16 | not yet understood |
| 3 | u16 | name |
| 5 | u32 | *only if flag `0x04` (structure) or `0x40` (typedef) is set*: the offset of the structure's TAG, or of the typedef's ID, in the symbol area |
| 5 or 9 | u32 | attr: the **type** in the low byte, and bit `0x20` of the top byte if it **lives in a register** |
| 9 | i32 | the register number (D0-D7 = 0-7, A0-A7 = 8-15), or a signed offset from the **stack pointer on entry** to the function, where the return address is: `-4` is the first longword below it, `+4` the first parameter on the stack |

The type of an ID is, from the inside out: the typedef it names (`0x40`), or
else the structure (`0x04`), or else the basic type in the attr's low byte
(below); then the pointer and array levels of the declarator, described
under the CTX records below.

Basic types (the attr's low byte; `0x08` is added for unsigned):

| Code | Type | Code | Type |
| --- | --- | --- | --- |
| `0x00` | char | `0x02` | int (32 bits) |
| `0x81` | short | `0x82` | long |
| `0x04` | float | `0x05` | double |
| `0x07` | void | | |

`int` and `long` are both 32 bits here but are distinct types. The `OPTS`
block records `sizeof(int)` for the module. `void` appears only behind a
pointer (`void *`) or as what a function returns; there is no variable of
type `void`. `long double` is a `double`, and `long long` a `long`.

An ID with the context flag (`0x20`) is followed at once by a chain of `CTX`
records. The declarator's levels are listed **from the outside in**, and if
the outermost is a pointer it is the ID's `0x10` flag instead of a CTX:

| C | `0x10` | CTX records |
| --- | --- | --- |
| `char *p` | yes | none |
| `char **argv` | yes | PTR |
| `int a[4]` | | ARRAY 4 |
| `char *a[3]` | | ARRAY 3, PTR |
| `char (*pa)[3]` | yes | ARRAY 3 |
| `int m[2][3]` | | ARRAY 2, ARRAY 3 |
| `int *ip[2][4]` | | ARRAY 2, ARRAY 4, PTR |
| `int (*fn)(void *)` | yes | FUNC |
| `void (**ff)(void)` | yes | PTR, FUNC |

A CTX is one byte, `02` for a pointer, `04` for an array or `01` for a function
(that returns the type), plus `08` if another CTX follows it; an array is
followed by a u32 length, `0xFFFFFFFF` if it has none (`extern int a[];`).
`dumpobj -d` shows them as `CTX : PTR`, `CTX : FUNC` and
`CTX : ARRAY length3 next`. The parameters of a function are not recorded.
The attr's low byte is the type that the whole declarator is made of (what a
function returns, what a pointer points to, the elements of an array).

### TAG and MEM: structures, unions and enumerations

A `TAG` is shaped like an ID: u8 flags, u16 (unknown), u16 name and u32 attr,
then a u32 **size in bytes** where an ID has its location. What it declares
is in the attr:

| attr | |
| --- | --- |
| top byte has `0x10` (`0x10000090`, `0x10200090`) | a structure |
| the same, with bit `0x01` of the low byte (`0x10000091`) | a **union** |
| no `0x10` in the top byte, low byte `02` (`0x00000002`) | an **enumeration** |
| `0x00500000` plus `00`, `01` or `02` in the low byte, and a size of 0 | a structure, union or enumeration that is **declared and not defined** (`struct node;` and then `struct node *p;`) |

A tag that is declared and not defined has the members flag (`0x10`) like a
defined one, and **nothing follows it**: what comes next is another record, not
its members, and it is told by its attr. A tag declared first and defined later
is one TAG, the defined one. gdb is given a declaration for it, so `print *p`
says `<incomplete type>`.

A structure or a union is followed, if bit `0x10` of its flags is set, by its
members, one `MEM` after another until one without the "next" flag. The members
of a union are all at offset 0.

An **enumeration** is followed by its enumerators, as IDs, one for each,
until one without the "next" flag. The enumerator's value is where an ID has
its location (`-2` is stored as such). A variable of the type refers to the TAG
as to a structure (flag `0x04`, the TAG's offset), with the attr `02`.

A `MEM` is like an ID, but its flag bits are **not** the same:

| Flag | ID | MEM |
| --- | --- | --- |
| `0x01` | | a structure, union or enumeration: its TAG's offset follows the name |
| `0x02` | next | "aggrn": a type with no tag, which follows (below) |
| `0x04` | a structure, union or enumeration (offset follows) | pointer |
| `0x08` | "aggrn" | context: CTX records follow |
| `0x10` | pointer | next |
| `0x20` | context: CTX records follow | typedef: the typedef's offset follows the name |
| `0x40` | typedef (offset follows) | bit-field |

| Offset | Size | |
| --- | --- | --- |
| 0 | u8 | flags, as above |
| 1 | u16 | not yet understood |
| 3 | u16 | name |
| 5 | u32 | *only with flag `0x01` or `0x20`*: the offset of the member's TAG or typedef |
| 5 or 9 | u32 | attr: the member's basic type, as in an ID |
| 9 or 13 | u32 | the member's byte offset in the structure; for a bit-field see below |

The pointer and array levels of a member are written as in an ID, with the
flag `0x04` for an outermost pointer and CTX records after the MEM, so a
member can be `char name[8]`, `int *ips[2]`, `char **words` or
`int (*fn)(void *)`, and a member can have a typedef type.

#### Types with no tag inside others

A member whose type is a structure, union or enumeration that has no tag
(`struct { int x; int y; } pt;`, `union { long l; short w; } v;`,
`enum { OFF, ON } state;`) has the flag `0x02` ("aggrn") and no offset of a
TAG: its type is the **TAG that follows the member** (and its CTX records, for
`struct { char c; } arr[2];` or `struct { int p; } *ptr;`), written *inside the
chain of members*:

```text
  32--TAG : se  next  attr0x10000000  size12
  45--MEM : t  next  attr0x2  field1660  offset0
  58--MEM : pt  aggrn  attr0x0  field1660  offset4
  71--TAG :   attr0x10000090  size8
  84--MEM : x  next  attr0x2  field1660  offset0
  97--MEM : y  attr0x2  field1660  offset4
 110--TAG : SymbolicTag  stag71
```

The nameless TAG is followed by its own members, which may nest the same way,
and only then comes the next member of the enclosing structure, if the member
that has the tag also has the "next" flag (`first` and `second` in `struct {
int t; struct {...} first; union {...} second; int tail; }`). A reader that
goes from member to member by their lengths is lost at the first one. A
function's own tags nest the same way, so what follows them (its typedefs,
`static`s and locals) is further on than the end of the last member.

A chain of TAGs holds, besides TAGs, **5-byte `SymbolicTag` records**: a u8 of
flags (`0x04`, and `0x02` "next"), then the u32 offset of a nameless TAG that
is nested in another's members, one after the TAG that has it (or, for a
typedef, after its structure's). They are told apart from a TAG by not having
flag `0x08`, which every TAG has (`0x18`, `0x1a`). Nothing needs them to find a
type.

A C11 nameless member (`struct { short c; short d; };` in a union, with no
declarator) is **not** a member for SAS/C 6.58 at all: the compiler drops it, and
leaves its tag in the debug information with nothing that refers to it, so
`sizeof` and gdb agree that the union does not have those fields.

A pointer to the structure itself (`struct node *next`) is just a MEM with
the pointer and structure flags and the offset of its own TAG, so a decoder
has to keep track of which structures it is already inside.

#### Bit-fields

A bit-field MEM has flag `0x40` and is **15 bytes** long: the last u32 is not
a byte offset but

| Offset | Size | |
| --- | --- | --- |
| 0 | u8 | the bit offset of the field |
| 1 | u8 | its width in bits |
| 2 | u16 | not yet understood (0) |

and a u16 follows it, the **byte offset** of the position the bit offset is
counted from. The bits are numbered from the **most significant** bit of the
byte: the first field of `struct { unsigned a:3; unsigned b:5; int c:8; }` has
bit offset 0 and, set to 5, is the top three bits of the first byte (`101`),
and the fields go on in that order (`0xB1 0xFD` for 5, 17 and -3). A field
may run on past the type it is declared as: in a structure with `unsigned
a:3; int b:3; unsigned char c:2; char d:2; unsigned short e:4; short f:4`,
the bit offsets are 0, 3, 6, 8, 10, 14. A field that does not fit in the
rest of its unit starts at the next boundary of its type, which a bit offset
cannot say (`char pad; unsigned x:4;` has `x` at byte 2, bit offset 0), so
each field has the byte offset too.

The **attr** of a bit-field does not say what it was declared as. Its low three
bits are the size class of the structure's storage unit (0 for one byte, 1 for
two, 2 for four), `0x08` means unsigned and `0x40` signed, and `0x80` means
the field reaches past the first byte. A plain `int`, `char` or `short`
bit-field is **unsigned** in SAS/C (`int a:3` set to -2 reads back as 6), and
only `signed int` is signed, so a field is signed if and only if `0x40` is set.
Its declared type is not recorded either, so gdb is given the type of the unit,
`unsigned int` for a field declared `unsigned long` or `unsigned char`, and
`ptype` shows that.

A **typedef** is an ID in the TDEFS list (the GIH tells where). Its attr gives
a basic type, or it points at a structure; `0x08` ("aggrn", which `dumpobj`
reports as "the IDAGGRN bit") means the structure is the TAG immediately
after the ID. A variable declared with the typedef has flag `0x40` and the
typedef's offset. A typedef can be of a pointer or a function pointer, with CTX
records after it (`typedef void (*handler)(int);`).

Not decoded: the `TAGS` and `PPS` lists themselves (the GIH locates them).
A variable whose type contains something not decoded is left out, and so is
a structure that does.

### File-scope variables

The GIH's `STATS` offset locates the chain of file-scope `static` variables
and its `EXTS` offset the global ones, both of IDs like a function's. In
these the ID's last field is **not a stack offset**: it is the variable's
offset in the module's **data** or **BSS**, which the top byte of the attr
says: `0x80` BSS (else data), `0x01` defined in this module, `0x02` declared
`extern` only (not a variable of this module; skipped), `0x10` external
linkage.

These offsets stay relative to the module after linking: the executable may
hold many modules, so the module's data and BSS start somewhere in its
data hunk(s). SAS/C's default model merges BSS into the data hunk, so one
hunk holds `_init` at 0 (the module's data) and `_g` at 152 (its BSS). The
base is recovered from the `HUNK_SYMBOL` of an exported variable (`_name`):
the symbol's value minus the variable's offset in its module. A `static`
shares the base of its kind. A module with no exported variable of a kind
gives no way to place that kind's variables, so they are left out, unless the
link also wrote a map file.

**The link map** (`slink ... MAP prog.map H`, or `sc ... LINK ADDSYM MAP`,
which writes `MAP prog.map,h` into the link file) has a *hunk section* that
lists every module's code, data and BSS with the offset of each in its hunk.
The module is found by where its code is (the `SRC6` block's base offset), and
its file and compilation unit give its data and BSS rows; the offset there is
the base, whether or not the module exports anything. Checked by running
programs that print the addresses of their own `static`s: a module's offset in
the map plus a variable's offset in its module is where the variable is, for
`static`s in data and in BSS, in a module that exports nothing and in several
modules of one program. The default model's data hunk holds the BSS after the
data and the map lists both under the one hunk; a link with a hunk of its own
for the BSS lists it as such. Each hunk's size in the map must be the
executable's (the map's size for a merged data hunk is without its BSS, as the
file has it); otherwise it is a map of another link and is not used.

```text
 num hunk         size filename         punit    type         base  alv     size
   0 text          5d4 LIB:c.o          c        code            0    0      2a0
                       sasc_statics.o   sasc_sta code          2a0    0       28
   1 __MERGED       60 sasc_statics.o   sasc_sta data            0    0        4
                       sasc_statics2.o  sasc_sta data            4    0        4
                       LIB:c.o          c        bss            60    0       34
                       sasc_statics.o   sasc_sta bss            94    0        8
                       sasc_statics2.o  sasc_sta bss            9c    0        4
```

volamos gives gdb the variables at the hunks' **linked** addresses, the
layout the linker made: the hunks one after another from 0, each of the size
`HUNK_HEADER` gives it (which counts the BSS). The ELF has a `.data` section
(no contents) at the first data hunk's linked address and a `.bss` at the
first BSS hunk's, and gdb moves them by the `qOffsets` the gdbserver reports,
the same that places the code. gdb moves only the first hunk of each kind, so
a variable in any other data hunk is left out. (gdb cannot be asked where its
own data symbols of a hunk file are: it puts every section of one at 0, and
the data symbols of a SAS/C executable come out at the code's address. Giving
it a section at the right linked address avoids asking.)

The `static`s declared in a function are the same: IDs in the function's own
chain (see [FUNC](#func-26-bytes)), with module data or BSS offsets and the
same attr bits. They are placed like the file-scope ones, from the same base,
and are in scope in their function only (`info locals` shows them).

### The stack frame

SAS/C code has **no frame pointer**: it does not use `link a5` (checked on
functions with stack locals and stack parameters). A frame, from the stack
pointer at entry downwards, is:

| Where | What |
| --- | --- |
| entry sp + 8, +12, ... | the second and later parameters pushed by the caller (the first is at +4; arguments are pushed right to left) |
| entry sp + 4 | the first parameter, if it is passed on the stack |
| entry sp | the return address |
| entry sp - 4, -8, ... | the stack locals (`offset` in an ID) |
| below the locals | the saved FP registers, 12 bytes each (`fmovem.x fp6-fp7,-(sp)`), then the saved registers, the lowest register at the lowest address (`movem.l regs,-(sp)` or `move.l reg,-(sp)`) |

A prologue is a stack check, then room for the locals (`subq`/`suba #n,sp`),
then the register save. `afstrt` is the size of locals and saved registers
together. The first parameters are copied into registers in the prologue, and
the ID says which; a parameter's ID with a positive offset is where the
caller put it on the stack.

The caller pushes a call's arguments (`move.l d7,-(sp)`, `pea ...`) and pops
them after the call, sometimes a few instructions later, so inside a call the
stack pointer is lower than the frame says. That is what makes unwinding
need care, and why volamos writes call-frame information from the
frame size and the register mask, and a row for each call that has a pop
after it (it gives up on a call followed by another before any pop).

**The limits of that:** the frame information describes a function after its
prologue and around calls. At an `rts` or while registers are being restored
it is not exact, so stepping into the last instructions of a function can show
a wrong caller until the return.

SAS/C also sometimes pushes the arguments of several calls in a row and pops
them all once, at the end:

```text
pea  sp@(36)       ; push, call
bsr  sink
pea  sp@(32)       ; push again before the first is popped
bsr  sink
...
lea  sp@(20),sp    ; one pop for all five
```

The amount to pop is not known per call, so only the last call before the
pop gets a row, and in the earlier calls `up` shows the caller's variables
4 bytes (one pushed argument) off for each push still pending. Following
that exactly needs the length of every instruction, which volamos does not
decode here.

## Checking a build with dumpobj

SAS's own `dumpobj -d` prints all of this in readable form, and runs under
volamos:

```console
$ volamos -V WORK:. SC:c/dumpobj -d WORK:prog.o
H_DEBUG record   size = 104
Offset:0 Type: SRC6    Name: WORK:prog.c
Codesize:44  Symsize:128
   0--HEADER-- ver6.00  gih97  strtab114 strlen12

  97--GIH : FUNC:2
-FUNCTION LIST-
 100--FMAP: off32  flno3 llno4
  32--FUNC: two  parms attr0x1200002
          : afstrt4 prmsiz4 reg0x80 freg0x0
  58--ID  : n   attr0x28000002 offset7
 107--FMAP: off71  flno7 llno8
  71--FUNC: main attr0x11200002
          : afstrt0 prmsiz0 reg0x0 freg0x0
```

The numbers before each record are the offsets used above. Without `-d` it
lists only that a debug record exists.

## Sources and tests

- RKRM: AmigaDOS, *Hunk Debug Syntax* (the `LINE` block and the 24-bit
  words). Michael Sinz's `findhit.c` (Enforcer) reads `LINE` and the older SAS/C
  5.x `SRC ` block, and confirms the 24-bit masking and the 6.50 quirk.
- The `SRC6` layout: reverse engineered here, with `dumpobj -d` as the
  oracle. `crates/volamos-core/src/sasc.rs` is the decoder, and its tests
  (`sasc_testdata.rs`) use real SAS/C 6.58 blocks and the values
  `dumpobj` printed for them.
- Not found anywhere public: a description of `SRC6`, `HEAD` or the
  symbolic records. amitools, vasm, vlink and the gcc tools handle `LINE` only.
