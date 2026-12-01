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
basic types, pointers, arrays, structures with their members, and typedefs
of these:

```console
(gdb) info locals
p = {x = 1, y = 2}
arr = {4, 5, 6}
name = "ab\000\000\000\000\000"
pp = 0x9fff94
```

File-scope variables, the globals and the `static`s, work too (`print
initialized`, `set var calls = 7`), see
[File-scope variables](#file-scope-variables) below.

**Not covered:** unions, bit-fields, arrays inside structures, programs with
more than one code hunk (only the first is used), and variables that move between
registers in optimised code. A variable of a type that is not covered is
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

### FMAP, 7 bytes

| Size | |
| --- | --- |
| u8 | last line − first line |
| u32 | offset of the function's FUNC record |
| u16 | first line |

### FUNC, 26 bytes

| Offset | Size | |
| --- | --- | --- |
| 0 | u16 | what follows the record: `0x08` parameters, `0x80` locals (more bits for aggregates and others) |
| 2 | u16 | not yet understood |
| 4 | u16 | name (offset into the string table) |
| 6 | u32 | attr (`0x11200002` for an external function, `0x01200002` for a static one) |
| 10 | u32 | the function's code offset in the module |
| 14 | u16 | not yet understood |
| 16 | u16 | `afstrt` (dumpobj's name): the bytes of stack the function uses below its return address, the stack locals and the saved registers together (16 for four saved registers, 68 for 68 bytes of locals, 16 for 8 of each) |
| 18 | u16 | not yet understood |
| 20 | u16 | `prmsiz`: bytes of parameters on the stack |
| 22 | u16 | registers saved: bit *n* is D0-D7, A0-A7 as 0-15 |
| 24 | u16 | floating-point registers saved |

The parameters, then the locals, follow as **ID** records, each chain ending
at the first ID without the "next" flag.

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

`int` and `long` are both 32 bits here but are distinct types. The `OPTS`
block records `sizeof(int)` for the module.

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

A CTX is one byte, `02` for a pointer or `04` for an array, plus `08` if
another CTX follows it; an array is followed by a u32 length, `0xFFFFFFFF` if
it has none (`extern int a[];`). `dumpobj -d` shows them as `CTX : PTR` and
`CTX : ARRAY length3 next`.

### TAG and MEM: structures

A structure is a `TAG`, shaped like an ID: u8 flags, u16 (unknown), u16 name
and u32 attr, then a u32 **size in bytes** where an ID has its location. If
bit `0x10` of its flags is set its members follow immediately, one `MEM` after
another until one without the "next" flag:

| Offset | Size | |
| --- | --- | --- |
| 0 | u8 | flags: `0x01` the member is a structure (a u32 TAG offset follows the name), `0x04` pointer, `0x10` next |
| 1 | u16 | not yet understood |
| 3 | u16 | name |
| 5 | u32 | *only if flag `0x01`*: the offset of the member's structure TAG |
| 5 or 9 | u32 | attr: the member's basic type, as in an ID |
| 9 or 13 | u32 | the member's byte offset in the structure |

A pointer to the structure itself (`struct node *next`) is just a MEM with
flags `0x01 | 0x04` and the offset of its own TAG, so a decoder has to keep
track of which structures it is already inside.

A **typedef** is an ID in the TDEFS list (the GIH tells where). Its attr gives
a basic type, or it points at a structure; `0x08` ("aggrn", which `dumpobj`
reports as "the IDAGGRN bit") means the structure is the TAG immediately
after the ID. A variable declared with the typedef has flag `0x40` and the
typedef's offset.

Not decoded: the `TAGS` and `PPS` lists themselves (the GIH locates them),
unions, bit-fields, and a MEM that is an array or has a typedef type (their
flag bits aren't known). A structure containing one of these is left out, and
so are the variables of that type.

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
gives no way to place that kind's variables, so they are left out.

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
| below the locals | the registers the function saves, the lowest register at the lowest address (`movem.l regs,-(sp)` or `move.l reg,-(sp)`) |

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
