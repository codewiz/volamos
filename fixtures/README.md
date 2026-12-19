# fixtures/

Test fixtures for `volamos`'s hunk loader, trap dispatch, and
`dos.library`/`exec.library` handlers. These are hand-authored,
deliberately tiny, and not part of the normal `cargo build`; they exist
purely to be loaded and run by `volamos-core`'s tests.

## `hello`

A minimal two-hunk AmigaOS CLI executable. Source: `hello.s` (vasm mot
syntax). It:

1. Loads D1 with a pointer to a null-terminated string, `"Hello from
   volamos\n"`, held in its DATA hunk.
2. Calls **dos.library's `PutStr`** via a standard negative-offset LVO
   jump: `jsr _LVOPutStr(a6)`, i.e. `jsr -948(a6)` — offset **-948**
   (0x3B4 / 948 decimal) is `PutStr`'s real jump-table offset in
   dos.library. This is the *only* library call the program makes.
3. Sets `D0 = 0` (`moveq #0,d0`) as its process exit code.
4. Returns with a plain `rts`.

### Calling convention this fixture relies on

- **A6** is assumed to already hold a library base pointer when the
  program starts. For Phase 1 this is a fake dos.library base the
  runtime sets up specifically so the one `PutStr` LVO call can be
  trapped (illegal-instruction / A-line style) and dispatched to a
  hand-registered Rust handler. There's no real
  `OpenLibrary("dos.library",0)` call in this fixture — Phase 1 only
  fakes the single LVO it needs, per `docs/plan.md`'s T3/T4 scope.
- **Exit convention**: this program does not call `Exit()`. The runtime
  is expected to arrange, at process setup, that the return address
  sitting on the stack when the program starts points at an internal
  exit stub. A plain `rts` at the end of `main` then transfers control
  there with `D0` already holding the intended process exit code —
  the same shape a compiled C `main`'s epilogue produces.

### Byte layout of the `hello` binary

Two hunks, no relocations except one:

| Offset | Bytes | Meaning |
|---|---|---|
| `0x00` | `00 00 03F3` | `HUNK_HEADER` |
| `0x04` | `00 00 0000` | resident library name table: empty |
| `0x08` | `00 00 0002` | `table_size` = 2 hunks |
| `0x0C` | `00 00 0000` | `first_hunk` = 0 |
| `0x10` | `00 00 0001` | `last_hunk` = 1 |
| `0x14` | `00 00 0004` | hunk 0 size = 4 longwords (16 bytes) |
| `0x18` | `00 00 0005` | hunk 1 size = 5 longwords (20 bytes) |
| `0x1C` | `00 00 03E9` | `HUNK_CODE` |
| `0x20` | `00 00 0004` | code hunk size, 4 longwords |
| `0x24` | `22 3C` | `move.l #imm,d1` opcode |
| `0x26` | `00 00 0000` | immediate operand (placeholder; fixed up by the reloc below) |
| `0x2A` | `4E AE` | `jsr <disp16>(a6)` opcode |
| `0x2C` | `FC 4C` | displacement = -948 |
| `0x2E` | `70 00` | `moveq #0,d0` |
| `0x30` | `4E 75` | `rts` |
| `0x32` | `4E 71` | `nop` (alignment padding to a 4-byte hunk boundary) |
| `0x34` | `00 00 03EC` | `HUNK_RELOC32` |
| `0x38` | `00 00 0001` | 1 offset in this group |
| `0x3C` | `00 00 0001` | target hunk = 1 (the data hunk) |
| `0x40` | `00 00 0002` | offset 0x02 within hunk 0 (the immediate operand above) |
| `0x44` | `00 00 0000` | terminates the `HUNK_RELOC32` group list |
| `0x48` | `00 00 03F2` | `HUNK_END` (ends hunk 0) |
| `0x4C` | `00 00 03EA` | `HUNK_DATA` |
| `0x50` | `00 00 0005` | data hunk size, 5 longwords |
| `0x54` | `"Hello from volamos\n\0"` | 20 bytes, the message (already longword-aligned) |
| `0x68` | `00 00 03F2` | `HUNK_END` (ends hunk 1) |

Total file size: 108 bytes.

The program's entry point is the load address of hunk 0 (offset `0x24`
in the file, i.e. the `move.l` instruction).

### Regenerating

With `vasm` (`vasmm68k_mot`) available:

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/hello fixtures/hello.s
```

`vasm` was not available on the machine this fixture was authored on,
so the committed `fixtures/hello` binary was instead produced by hand
with `fixtures/gen_hello.py`, a heavily-commented Python script that
hand-assembles the exact same program byte-for-byte (each opcode word
and its encoding is explained inline). Regenerate it with:

```sh
python3 fixtures/gen_hello.py
```

If both `hello.s` and `gen_hello.py` exist, they're meant to describe
the *same* program; if you change one, update the other to match (or
just re-assemble with vasm and let it supersede the hand-assembled
version once vasm is available).

## Phase 2 (T14) fixtures: `filetest`, `dirtest`, `echoargs`

Three more hand-authored fixtures, in the same dual `.s` + `gen_*.py`
style as `hello`, added for Phase 2's file I/O / volumes-and-assigns
work (`docs/plan.md`'s T14, the phase's "done" criterion). Unlike
`hello` (which relies on a pre-seeded `A6`, a Phase 1 shortcut), all
three use the **real AmigaOS startup flow**: they read `AbsExecBase`
from guest address 4 (`move.l 4,a6`) and call
`OpenLibrary("dos.library", 0)` via `-552(a6)` themselves, exactly like
a real compiled program's startup code would, then use the returned
base in `A6` for every dos.library call.

### Shared assembler: `amiga_asm.py`

Hand-assembling three programs with branches and a loop (byte-exact,
without vasm) by literally computing every displacement by hand -- the
way `gen_hello.py` computes its one reloc -- doesn't scale. `amiga_asm.py`
is a tiny, purpose-built two-pass "assembler" (not general-purpose: one
method per instruction shape these three fixtures actually use, each
derived from the M68000 Programmer's Reference Manual's encoding tables,
same derivation style as `gen_hello.py`'s inline comments) that the three
`gen_*.py` scripts share: it tracks code/data labels, resolves branch
displacements (PC-relative, no relocation needed) and absolute pointers
into the data hunk (emitted as `HUNK_RELOC32` entries, exactly like
`gen_hello.py`'s single hand-written one) once every label's final
hunk-local offset is known. See its module docstring for the full
design.

Each fixture is a single CODE hunk + a single DATA hunk (same two-hunk
shape as `hello`).

### `filetest`

Source: `filetest.s`; generator: `gen_filetest.py`.

1. Real startup: `AbsExecBase` -> `OpenLibrary("dos.library", 0)` -> `A6`.
2. `Open("TEST:out.txt", MODE_NEWFILE)`. On failure (`D0 == 0`), PutStr
   a fixed `"ERR\n"` marker and exit with `D0 = 1` -- the simplest
   documented option in `docs/plan.md`'s T14 entry, rather than decoding
   `IoErr()` into a printed decimal number.
3. `Write` a fixed message string to it, `Close` it.
4. Reopen the same path `MODE_OLDFILE`, `Read` the same number of bytes
   back into a zeroed 64-byte scratch buffer, `Close` it.
5. `PutStr` the read-back buffer (already NUL-terminated -- the buffer
   is zero-filled and the message is well under 64 bytes) and exit 0.

Run with a volume mapping for `TEST:`, e.g.
`volamos -V TEST:/some/hostdir fixtures/filetest`, it prints the message
it wrote and reads back, and leaves `out.txt` on the host containing the
same bytes. Without any `-V`/`-a`/`--cwd`/`--auto-assign` flag at all (no
`Vfs` installed), `Open` always fails, so it prints `ERR` and exits 1 --
this is also how the fixture demonstrates `IoErr()`-driven failure.

### `dirtest`

Source: `dirtest.s`; generator: `gen_dirtest.py`.

1. Real startup (as above).
2. `Lock("TEST:dir", SHARED_LOCK)`. On failure, `"ERR\n"` + exit 1 (same
   convention as `filetest`).
3. `Examine(lock, fib)` to initialize the `ExNext` iterator, then loop:
   `ExNext(lock, fib)` until it returns `DOSFALSE` (no more entries).
   Each iteration copies `fib_FileName` (a NUL-terminated C string,
   `TEXT[108]`, at `fib+8` -- NDK `dos/dos.h`) into a scratch buffer as
   `"<name>\n\0"`, and `PutStr`s it.
4. `UnLock(lock)`, exit 0.

Run with a volume mapping providing a `TEST:dir` directory, e.g.
`volamos -V TEST:/some/hostdir fixtures/dirtest` (with a `dir`
subdirectory under `hostdir`); it prints one line per entry. Directory
enumeration order matches `crate::doslock`'s own (sorted byte-wise, for
deterministic output).

### `echoargs`

Source: `echoargs.s`; generator: `gen_echoargs.py`.

1. Real startup, saving the command-line pointer into `A2` *before* the
   `OpenLibrary` call, then reading it back from `A2` afterward --
   `OpenLibrary`'s own *documented* convention only says `A1` = name,
   `D0` = version, but `A0` is still a scratch register across any
   library call, and real Kickstart's `OpenLibrary` does clobber it even
   though volamos's own doesn't. **Found the hard way, via real
   Kickstart hardware (issue #63)**: an earlier revision read the
   command-line pointer back from `A0` after the call, assuming it
   survived -- worked under volamos, produced empty output on every real
   Kickstart ROM tested.
2. `PutStr(a2)`: the runtime (`Runtime::new` in
   `crates/volamos-core/src/dispatch.rs`) already leaves the guest
   command-line buffer `'\n'`-terminated *and* NUL-terminated, so it's
   already a valid `CString*` -- no copying needed.
3. Exit 0.

`volamos fixtures/echoargs foo bar` prints `foo bar \n` (a trailing
space before the newline -- real AmigaOS's own convention, also
confirmed via real Kickstart hardware, issue #63, and now matched here
too); with no guest args, the buffer is still just `"\n"` (no leading
space, and the trailing newline is unconditional), so it prints `\n`.

### Regenerating

Same rule as `hello`: with `vasm` (`vasmm68k_mot`) available,

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/filetest fixtures/filetest.s
vasmm68k_mot -Fhunkexe -nosym -o fixtures/dirtest  fixtures/dirtest.s
vasmm68k_mot -Fhunkexe -nosym -o fixtures/echoargs fixtures/echoargs.s
```

`vasm` was not available on the machine these fixtures were authored on
(same as `hello`), so each committed binary was produced instead by its
`gen_*.py` script:

```sh
python3 fixtures/gen_filetest.py
python3 fixtures/gen_dirtest.py
python3 fixtures/gen_echoargs.py
```

If you change a `.s` file, update its `gen_*.py` counterpart to match
(they're meant to describe the same program), or re-assemble with vasm
and let it supersede the hand-assembled version once vasm is available.

## Phase 3 (stage 7) fixture: `systest`

Source: `systest.s`; generator: `gen_systest.py` (same dual convention
and `amiga_asm.py` assembler as the Phase 2 fixtures).

1. Real startup (as above).
2. `SystemTagList("TEST:echoargs sys arg", NULL)` (`-606(a6)`, `D1` =
   command string, `D2` = `NULL` tag list): the runtime's host-side
   system runner resolves `TEST:echoargs` through the `Vfs`, loads it,
   and runs it to completion as a *nested* guest program -- its output
   (`sys arg\n`, see the `echoargs` section above) appears on stdout
   before anything the parent prints afterward.
3. If `SystemTagList`'s `D0` (the nested program's exit code, or -1 on
   failure to invoke) is nonzero, exit 99.
4. Otherwise `PutStr("after system\n")` and exit with the distinctive
   success code 42.

Run e.g. `volamos -V TEST:/dir/containing/echoargs fixtures/systest`;
`crates/volamos/tests/dosseg_e2e.rs` drives exactly that. Regenerate
with `python3 fixtures/gen_systest.py` (or vasm, same rule as above).

## vamos gap audit fixture: `runcmdtest`

Source: `runcmdtest.s`; generator: `gen_runcmdtest.py` (same dual
convention and `amiga_asm.py` assembler as the other fixtures above).
The `LoadSeg`+`RunCommand`+`UnLoadSeg` counterpart to `systest`'s
`SystemTagList()` test, added implementing `RunCommand` as part of
closing gaps found comparing volamos's `dos.library`/`exec.library`
coverage against vamos's own (`docs/plan.md`'s dated entry).

1. Real startup (as above).
2. `LoadSeg("TEST:echoargs")` (`-150(a6)`, `D1` = name string): resolves
   `TEST:echoargs` through the `Vfs`, reads and parses it, and builds a
   seglist. `D0` = the seglist's own `BPTR`, saved to `D1`.
3. `RunCommand(seg, stack=8192, paramptr="run cmd", paramlen=7)`
   (`-504(a6)`): the runtime's host-side system runner re-runs the
   program the seglist was loaded from as a *nested* guest program (the
   same nested-execution path `SystemTagList` uses, via
   `DosState::run_command` -- see `crate::dosseg`'s module docs), with
   `run`/`cmd` as its guest command-line args -- its output (`run
   cmd\n`, see the `echoargs` section above) appears on stdout before
   anything the parent prints afterward.
4. If `RunCommand`'s `D0` (the nested program's exit code, or -1 on
   failure to invoke) is nonzero, exit 99.
5. Otherwise `UnLoadSeg(seg)` (`-156(a6)`, `D1` still holds the seglist
   `BPTR`), `PutStr("after runcommand\n")`, and exit with the
   distinctive success code 43.

Run e.g. `volamos -V TEST:/dir/containing/echoargs fixtures/runcmdtest`;
`crates/volamos/tests/runcmdtest_e2e.rs` drives exactly that. Regenerate
with `python3 fixtures/gen_runcmdtest.py` (or vasm, same rule as above).

## Phase 3 (stage 8) fixtures: `exectest`, `recurse`

Two more fixtures, in the same dual `.s` + `gen_*.py` style, added for
Phase 3 stage 8 (`docs/plan.md`'s "fixtures + end-to-end tests" done
criterion): CLI-level coverage, through real hunk-loaded execution, for
the Phase 3 handlers that otherwise only had in-crate unit tests --
`exec.library`'s `AllocMem`/`FreeMem`/`AllocVec`/`FreeVec`
(`execmem.rs`), `utility.library` opened for real via `OpenLibrary`
(`utility.rs`), `exec.library`'s `FindTask`/`SetSignal` plus
`dos.library`'s `CheckSignal` (`exectask.rs`), and the guest
stack-overflow guard (also `exectask.rs`).

### `exectest`

Source: `exectest.s`; generator: `gen_exectest.py`.

1. Real startup: `AbsExecBase` -> `OpenLibrary("dos.library", 0)`
   (unchecked, matching every earlier fixture) -> `A3`, kept as
   *storage* only (not left as the active library base for calls --
   this fixture interleaves `exec.library` calls, needing `A6` =
   `EXEC_LIBRARY_BASE`, with `dos.library`/`utility.library` calls,
   needing `A6` = that library's own base; `A6` is swapped to the
   right base immediately before every `jsr`). **Found the hard way
   (2026-08-20, issue #6)**: an earlier revision left `A6` = `ExecBase`
   throughout and called `dos.library`/`utility.library` functions with
   their base in `A3`/`A4` directly, relying on volamos's trap
   dispatcher resolving purely from where a `jsr` physically lands
   rather than any "current A6" notion -- that worked under volamos,
   but crashed on real Kickstart: real `utility.library`'s
   `GetTagData` (confirmed via Copperline against a real ROM)
   internally depends on `A6` holding its own base for a nested call
   of its own. Always swapping `A6` to the real target base before
   every library call, like every other fixture already does, is the
   real-hardware-correct convention.
2. `AllocMem(64, MEMF_CLEAR)` via `A6` = `EXEC_LIBRARY_BASE`: checks
   non-NULL (exit 1 on failure) and that the first byte reads `0` (exit
   2 on failure), writes a byte pattern past it, then `FreeMem`s the
   original 64-byte block. `AllocVec(20, 0)`/`FreeVec` round trip (exit
   3 if `AllocVec` returns NULL).
3. `OpenLibrary("utility.library", 0)` via `A6` (exit 4 if NULL; this
   runtime always resolves that name to the fixed `UTILITY_LIBRARY_BASE`
   -- it's registered as a real library at `Runtime::new` time, never
   the auto-created-fake-library path) -> `A4`, then `A6` = `A4` for
   the calls below. `Stricmp("AMIGA", "amiga")` via `A6` (exit 5 if
   nonzero). `GetTagData` on a tag list built directly in the DATA hunk
   (`{TAG_VAL, 7}, {TAG_DONE, 0}`, via `amiga_asm.py`'s
   `DataBuilder.u32s`, expects `7` back, exit 6 otherwise).
   `Strnicmp("HELLO1", "HELLO2", 6)` (expects nonzero -- exit 7 if it
   wrongly reports equal). `A6` is then restored to `ExecBase` before
   step 4.
4. `FindTask(NULL)` via `A6` (exit 8 if NULL). `SetSignal(0, 0)`
   (unchecked read), then `SetSignal(1<<5, 1<<5)` to set bit 5, then
   `A6` = `A3` (dos.library's base) for `CheckSignal(1<<5)` (expects
   exactly `1<<5` back -- exit 9 otherwise).
5. On full success: `PutStr("exec ok\n")` via `A6` (still dos.library's
   base from the `CheckSignal` swap) and exit `0`.

Every failure path `PutStr`s a single fixed `"ERR\n"` marker (the
`filetest.s` convention) with a distinct nonzero exit code (1-9) per
checked step, rather than decoding the failure into printed text.

Run `volamos fixtures/exectest` -- no `-V`/`-a` flags needed, nothing
here touches the filesystem; it prints `exec ok` and exits `0`.
`crates/volamos/tests/phase3_e2e.rs` drives exactly that.

### `recurse`

Source: `recurse.s`; generator: `gen_recurse.py`.

An infinite loop: one cheap `dos.library` call (`PutStr` of a one-byte
message) per iteration -- the call that actually re-checks the guest
stack bounds, since `crate::exectask::check_stack_bounds` only runs once
per *dispatched trap*, never on a bare instruction -- followed by a
`bsr` back to the top of the loop, which is what actually grows the
stack: each `bsr` pushes a 4-byte return address that's never popped
(there's no matching `rts`; the loop never returns). Needs no new
addressing-mode support from `amiga_asm.py`: `BSR`'s word format
(`0110 0001 dddddddd`) is identical in shape to `BRA`/`BEQ`/`BNE`'s, so
`CodeBuilder.branch` handles it already -- `CodeBuilder.BSR` (added
alongside `BRA`/`BEQ`, plus a new `BNE`, for these two fixtures) is
just the right opcode-base constant, no new fixup logic.

Run with a small `--stack`, e.g. `volamos --stack 4096 fixtures/recurse`
(4096 is `volamos_core::MIN_STACK_SIZE`, the CLI's own clamp floor): it
prints roughly a thousand `x` lines, then exits nonzero with a "stack
overflow" diagnostic on stderr once `A7` runs below the current task's
stack bounds -- proving the guard (`docs/plan.md`'s "stack-overflow bug
class vamos is known to hit") fires loudly instead of letting the guest
silently corrupt memory past its stack. `crates/volamos/tests/
phase3_e2e.rs` drives exactly that.

### Regenerating

Same rule as the earlier fixtures: with `vasm` (`vasmm68k_mot`)
available,

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/exectest fixtures/exectest.s
vasmm68k_mot -Fhunkexe -nosym -o fixtures/recurse  fixtures/recurse.s
```

Without vasm (as on the machine these were authored on), regenerate the
hand-assembled versions with:

```sh
python3 fixtures/gen_exectest.py
python3 fixtures/gen_recurse.py
```

If you change a `.s` file, update its `gen_*.py` counterpart to match.

## Phase L3 fixtures: `testlib`, `testlib_initfail`, `libcall`

Added for `library-device-loading-plan.md`'s phase L3 (real disk-based
`OpenLibrary`): a hand-authored `RTF_AUTOINIT` library pair plus a CLI
client that opens and calls one of them. Unlike every fixture above,
`testlib`/`testlib_initfail` are **not run directly** -- they're loaded
via the real `OpenLibrary` disk-load path (`crates/volamos-core/src/
execlib.rs`), exactly like a real `.library` file on `LIBS:`.

### `testlib`

Source: `testlib.s`; generator: `gen_testlib.py`.

A tiny, genuine `struct Resident`-headed `RTF_AUTOINIT`/`NT_LIBRARY`
library, **all in a single CODE hunk** (the struct Resident, AUTOINIT
table, absolute-pointer vector table, and name strings all live in the
same hunk as the code -- the real on-disk shape of a vasm-built `.library`
file; see the `.s` file's header comment for the full byte layout). Six
vectors: Open (increments `lib_OpenCnt`, a real library's own job, not
volamos's), Close/Expunge/Reserved (trivial), and two user vectors --
`UserFunc` (LVO -30, `moveq #42,d0`) and `AddFunc` (LVO -36, `D0 = D0 +
D1`) -- executed *natively* by the CPU backend once opened, no host
dispatch involved. `InitFunc` proves it really ran (writes a marker into
`lib_Revision`), that `A0`/`D0` were passed per the AUTOINIT calling
convention (two marker longwords past `struct Library`'s own 34 bytes),
and that the L2 trampoline supports a *nested* library call mid-init (an
`AllocMem` call, its result also stored as a marker).

`crates/volamos-core/src/execlib.rs`'s `loaded_library_e2e` test module
drives this fixture through real A-line trap dispatch end to end.

### `testlib_initfail`

Source: `testlib_initfail.s`; generator: `gen_testlib_initfail.py`.

Identical shape to `testlib`, except its `initFunc` unconditionally
returns `NULL` (refuses the open). Exercises `execlib.rs`'s `after_init`
NULL-init-result cleanup path (seglist unload + `make_library` allocation
freed, nothing leaked -- see `loaded_library_e2e`'s heap-free-bytes test).

### `testlib_noauto`, `testlib_noauto_nullret`, `testlib_noauto_refuse`, `testlib_noauto_keep`

Source: `testlib_noauto.s` (one source, selected by `SET VARIANT=0|1|2`);
build: `fixtures/build_testlib_noauto.sh`.

Non-`RTF_AUTOINIT` `NT_LIBRARY` fixtures (issue #133): `RT_FLAGS` is 0
and `RT_INIT` points at init code that is called directly (`D0` = 0,
`A0` = segList, `A6` = ExecBase). The init routine builds the library
with `MakeLibrary` (plus an `InitStruct` table setting the node
type/name/version/revision/id string) and `AddLibrary`. Variants:
`testlib_noauto` returns the base in `D0`; `testlib_noauto_nullret` adds
itself but returns `NULL` (exercises the by-name `LibList` fallback);
`testlib_noauto_refuse` frees its `MakeLibrary` block and returns `NULL`
without adding anything. Its Close vector expunges itself on the last
close (`Remove` + `FreeMem` of its own base) and returns the segList. `testlib_noauto_keep` is like `testlib_noauto` except its last Close leaves it resident; only its Expunge vector (reached via `RemLibrary`) removes it, refusing with 0 while open.

Unlike the other fixtures there is no `gen_*.py`: these were assembled
with the real PhxAss run under volamos itself (no vasm needed), so the
`.s` file uses PhxAss syntax.

### `testlib_peropen`, `testlib_peropen_free`

Source: `testlib_peropen.s`; build (no `gen_*.py`):

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/testlib_peropen fixtures/testlib_peropen.s
vasmm68k_mot -Fhunkexe -nosym -DFREE_BASE -o fixtures/testlib_peropen_free fixtures/testlib_peropen.s
```

An `RTF_AUTOINIT` library with per-opener bases, as libnix4.library has:
its Open returns a copy of the library base, so `CloseLibrary` gets a base
other than the library's own. Its Close vector frees the copy and, on the
last close, returns the segList. `testlib_peropen_free`'s last close first
unlinks and frees the library base itself, as libnix4.library's Expunge
does; `testlib_peropen` leaves that to the host. LVO -30 returns A6. Used
by `loaded_library_e2e`'s per-opener close tests.

### `libcall`

Source: `libcall.s`; generator: `gen_libcall.py`.

A CLI client, real startup convention (`.s`'s header comment has the full
flow): reads its one command-line argument (the library name) into a
scratch buffer, `OpenLibrary`s it (works for either a bare name via
`LIBS:` or a full path -- the same binary exercises both, since
`OpenLibrary`'s own name-resolution logic is what tells them apart), calls
both `testlib` user vectors and checks their results, re-opens the same
library to check `lib_OpenCnt` reads back `2`, `CloseLibrary`s both opens
(currently a no-op for a loaded library -- forward-compatible, L4 wires
the real Close vector), and exits `0`. Prints `user ok\n`/`add ok\n`/
`cnt ok\n` on success; `open failed\n` + exit 10 if `OpenLibrary` returns
NULL; `bad\n` + exit 20 if any check fails.

Run e.g.
`volamos -V SYS:/dir/with/libs -a LIBS:SYS:libs fixtures/libcall test.library`
(with `dir/libs/test.library` present) or with `SYS:libs/test.library` as
the argument instead, to exercise the full-path open.
`crates/volamos/tests/libcall_e2e.rs` drives both, plus the
library-missing failure path.

### Regenerating

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/testlib          fixtures/testlib.s
vasmm68k_mot -Fhunkexe -nosym -o fixtures/testlib_initfail fixtures/testlib_initfail.s
vasmm68k_mot -Fhunkexe -nosym -o fixtures/libcall           fixtures/libcall.s
```

or, without vasm, the authoritative toolchain-free build:

```sh
python3 fixtures/gen_testlib.py
python3 fixtures/gen_testlib_initfail.py
python3 fixtures/gen_libcall.py
```

`testlib`/`testlib_initfail` use `amiga_asm.py`'s
`build_single_hunk_executable` (added for this phase) instead of
`build_hunk_executable`, since they're single-CODE-hunk files with
self-targeting `HUNK_RELOC32` fixups rather than a separate DATA hunk --
see `gen_testlib.py`'s module docstring and `amiga_asm.py`'s
`dc_w`/`dc_l_imm`/`dc_l_selfptr`/`dc_bytes`/`resolve_self` for the
mechanics, and the handful of new `CodeBuilder` instruction encodings
(`movem_l_to_predec`/`movem_l_from_postinc`, `move_w_imm_to_disp_a`,
`move_l_a_to_disp_a`/`move_l_d_to_disp_a`, `move_w_disp_a_to_d`,
`addq_w_disp_a`, `cmpi_b_imm_to_d`/`cmpi_l_imm_to_d`, `clr_b_ind`,
`add_l_d_to_d`) they needed. If you change a `.s` file, update its
`gen_*.py` counterpart to match.

## issue #65 fixture: `memtest`

Source: `memtest.s`; generator: `gen_memtest.py`. Added to validate
volamos's `--sanitize` memory-sanitizer mode (heap redzones + a free
quarantine around `exec.library`'s `AllocMem`/`FreeMem`) end to end: a
deliberately buggy CLI program whose bugs `--sanitize` must catch, and
whose one *correct* mode it must not flag.

### What it does

Real startup (`AbsExecBase` -> `OpenLibrary("dos.library", 0)` via
`-552(a6)`, unchecked, same convention as every fixture since
`filetest.s`). The command-line pointer (`A0`) is copied into `A2`
*before* that first library call, since `A0` is scratch across a `jsr`
(see `gen_libcall.py`'s comment, and `echoargs.s`'s header comment for
the trailing-space-before-newline convention a non-empty guest command
line carries -- both matter for correctly recognising a keyword's end).

A small `strmatch` subroutine (`bsr`'d once per candidate keyword,
`A1`=command-line cursor/`A0`=candidate keyword, returns `D0`=1/0) picks
one of nine modes by comparing the leading command-line word against
`"clean"`/`"overrun"`/`"underrun"`/`"uaf"`/`"uninit"`/`"uninitpartial"`/
`"written"`/`"cleared"`/`"zerodep"`, requiring a space or newline immediately after
the match (so `"clean"` can't spuriously match a hypothetical
`"cleanup"` -- and, since `"uninit"` is a literal prefix of
`"uninitpartial"`, the same rule is what stops `"uninit"`'s own
candidate check from spuriously matching a `"uninitpartial"` command
line: the byte right after the `"uninit"` prefix is `'p'`, not a space
or newline, so `strmatch` correctly reports no match and dispatch falls
through to the `"uninitpartial"` candidate). No match -- including an
empty command line, which is just `"\n"` -- falls through to a usage
line.

Every mode `PutStr`s (`-948(a6)`) a short line naming what it's about to
do, then (except `usage`) calls `exec.library`'s `AllocMem` (`-198(a6)`,
`D0`=byte size, `D1`=requirements, returns `D0`=address or 0) for a
32-byte block, does its mode-specific access, then `FreeMem`s
(`-210(a6)`, `A1`=block, `D0`=byte size) the *same* 32 it allocated --
`crates/volamos-core/src/execmem.rs`'s `FreeMem` errors out loudly if
that size doesn't match what was actually allocated (both rounded up to
8), so getting this wrong would mask the fixture's own intended bug
behind an unrelated crash. A NULL `AllocMem` result is handled
uniformly (prints a failure line, exits 20) instead of dereferencing
NULL.

### Modes and expected `--sanitize` behaviour

| mode | what it does | expected sanitizer report |
|---|---|---|
| `clean` | alloc 32, write all 32 bytes, read all 32 back, free | **zero violations** -- the false-positive guard |
| `overrun` | alloc 32, write 1 byte at offset 32 (into the trailing redzone), free | heap-buffer-overflow **write** at `block+32` |
| `underrun` | alloc 32, read 1 byte at offset -1 (into the leading redzone), free | heap-buffer-overflow **read** at `block-1` |
| `uaf` | alloc 32, free it, read 1 byte at offset 0 of the freed block | **use-after-free read** at the freed block's start |

(no argument, or an unrecognised one) prints a usage line and exits 0.
Every mode exits `0` via a plain `rts` regardless of which bug it just
committed -- the *sanitizer's* job is to notice, not this program's own
exit code (`--sanitize` doesn't exist yet as of this writing; this
fixture and its expected-violations table above are what
`crates/volamos/tests/` will assert against once it lands).

Run e.g. `volamos fixtures/memtest clean` (no `-V`/`-a` needed -- nothing
here touches the filesystem).

### Uninitialized-read modes (issue #68) and expected `--sanitize-uninit` behaviour

Four more modes, added for issue #68's opt-in `--sanitize-uninit`
extra (uninitialized-heap-read detection, layered on top of
`--sanitize`'s existing redzone/free-quarantine checks -- see that
issue for why it's a separate flag rather than folded into
`--sanitize`: uninitialized-read detection is the noisiest class in
any sanitizer, and false-positive guards matter as much as the
positive cases). All four alloc without freeing anything unexpected
(same `AllocMem`/... /`FreeMem` shape as the other modes) and, per
`crates/volamos-core/src/execmem.rs`'s `MEMF_CLEAR` constant
(`1 << 16` = 65536), only `cleared` passes it:

| mode | what it does | expected under plain `--sanitize` | expected under `--sanitize-uninit` |
|---|---|---|---|
| `uninit` | alloc 32 bytes *without* `MEMF_CLEAR`, read offset 0 without ever writing it | nothing | one uninitialized-read report at `block+0` |
| `uninitpartial` | alloc 32 bytes without `MEMF_CLEAR`, write only offsets 0-15, read offset 20 (in the unwritten half) | nothing | one uninitialized-read report at `block+20` -- proves the detector is byte-granular, not per-allocation, since offsets 0-15 of this same block are genuinely `Valid` by the time of the read |
| `written` | alloc 32 bytes without `MEMF_CLEAR`, write all 32, read all 32 back | nothing | **nothing** -- false-positive guard: every byte read was written first |
| `cleared` | alloc 32 bytes *with* `MEMF_CLEAR`, read offset 0 without ever writing it | nothing | **nothing** -- second false-positive guard: `MEMF_CLEAR` memory is genuinely initialized (`exec.library` zeroed it), so it must never be reported as uninitialized even though this program itself never wrote it |

All four are silent under plain `--sanitize` today (verified by
actually running them -- see below), since `report_uninit` defaults
off; that silence is itself a useful check, proving these new modes
don't spuriously trip the *existing* redzone/free-quarantine
detectors. `--sanitize-uninit` did not exist yet as of this writing
(issue #68 is only adding the fixture coverage, not the flag itself),
so the `--sanitize-uninit` column above is the expected behaviour once
it lands -- not something observed directly.

Run e.g. `volamos fixtures/memtest uninit` or
`volamos --sanitize fixtures/memtest uninitpartial`.

### `--dirty-heap` mode (issue #80): `zerodep`

`uninit` (above) proves the *read* happens, but under volamos today that
read is always zero, so it can't show whether a guest program actually
*acts* on an uninitialized value differently depending on what garbage
was there -- the exact question issue #80's `--dirty-heap` flag exists
to answer. `zerodep` closes that gap: same `AllocMem(32, 0)` (no
`MEMF_CLEAR`) as `uninit`, but it reads a **longword** at offset 0
without ever writing it and **branches** on the value, `PutStr`ing a
different line down each path:

| path | condition | line printed |
|---|---|---|
| zero | read value `== 0` | `zerodep: read 0 -- took the zero path (this is the bug: it only works because the memory happened to be zero)` |
| non-zero | read value `!= 0` | `zerodep: read non-zero -- took the garbage path` |

Either way it then `FreeMem`s the block and exits 0 -- the sanitizer's
(or `--dirty-heap`'s) job is to make the difference visible, not to
crash the fixture.

Since volamos's `FlatMemory` starts zeroed regardless of `MEMF_CLEAR`,
`zerodep` takes the **zero path** under plain volamos today, every time
-- that's the latent bug `--dirty-heap` (not implemented as of this
writing) is meant to expose: a program that happens to work today
because volamos is more generous than real AmigaOS. Once `--dirty-heap`
fills non-`MEMF_CLEAR` allocations with a poison pattern (`0xA5A5A5A5`,
per the issue), the exact same binary should take the **garbage path**
instead -- a different line of output, trivially assertable from an
integration test.

Under `--sanitize-uninit`, `zerodep`'s longword read at offset 0 should
still report one uninitialized-read violation there, exactly like
`uninit` does -- `--dirty-heap`'s fill is required (per the issue) to
bypass the shadow map rather than heal it to `Valid`, so `--dirty-heap`
and `--sanitize-uninit` are meant to **compose**: run together, the read
sees `0xA5A5A5A5` (garbage path) *and* is still flagged as
uninitialized, rather than the two features cancelling each other out.

Run e.g. `volamos fixtures/memtest zerodep` or
`volamos --sanitize-uninit fixtures/memtest zerodep`.

### New `amiga_asm.py` encoders

Two new `CodeBuilder` instructions, added in the same style/rigor as
their neighbours: `move_b_imm_to_disp_a` (`move.b #imm,<disp16>(An)`,
same extension-word shape as `move_w_imm_to_disp_a` with the byte-size
opcode base) for `overrun`'s offset-32 poke, and `move_b_disp_a_to_d`
(`move.b <disp16>(An),Dn`, same shape as `move_w_disp_a_to_d`, byte-size
base) for `underrun`'s offset -1 read and `uaf`'s offset-0 read after
`FreeMem`.

### A real bug found while developing this fixture

The first version of `strmatch` used `tst.l d2`/`sub.l d2,d3` (full
32-bit compares) to test bytes loaded with `move.b (a0)+,d2` (which only
ever writes the *low* byte of `D2`). `D2` still held a leftover `0x2000`
from the `AllocMem` requirements setup earlier in a previous dispatch
attempt, so its high 24 bits were never actually zero -- `tst.l d2`
never saw a true zero at the candidate keyword's NUL terminator, so
*every* mode silently fell through to `usage` (caught by running the
fixture under `vamos` before trusting it: every one of `clean`/
`overrun`/`underrun`/`uaf` printed the usage line instead of its own
message). Fixed by explicitly zeroing `D1`/`D2` once before `strmatch`'s
comparison loop, so their untouched high bits stay zero throughout.

### Regenerating

`memtest.s` is written for, and was actually assembled with, the real
**PhxAss 4.40** assembler (Aminet freeware, not checked into this repo)
running *under `volamos` itself*, mapping a host directory as an Amiga
volume so PhxAss can read the source and write the binary:

```sh
mkdir -p /tmp/phxass_work && cp fixtures/memtest.s /tmp/phxass_work/
./target/debug/volamos -V work:/tmp/phxass_work ~/amiga/PhxAss/PhxAss work:memtest.s
cp /tmp/phxass_work/memtest fixtures/memtest
```

PhxAss emits a hunk **executable** directly (no linker or `EXE/S`
switch needed, since this program has no external references).

Since PhxAss isn't part of this repo and can't be relied on in CI (or
on a machine without it fetched from Aminet), `gen_memtest.py` (via
`amiga_asm.py`) remains the authoritative, byte-identical,
toolchain-free build actually committed as `fixtures/memtest`:

```sh
python3 fixtures/gen_memtest.py
```

**Cross-checked, not byte-identical, confirmed equivalent.** Both paths
were built and run (via `vamos` and via real `volamos`) for this issue;
they agree on every mode's output and exit code, but the *raw bytes*
differ: PhxAss's `(N)ormal Optimization` collapses several `bra`/`beq`/
`bne`/`bsr` word-form branches (`amiga_asm.py`'s `CodeBuilder.branch`
always emits the full displacement-word form, matching every other
fixture's hand-assembler convention) into their one-word short (8-bit
displacement) forms -- PhxAss itself reported "Bytes gained by
optimization: 28" for this exact source. Structurally the two binaries
are identical (`HUNK_HEADER`/`CODE`/`RELOC32`/`END`/`DATA`/`END`, same
number of relocations, same relocation targets once `memtest.s`'s data
section was declared `section data,data` -- PhxAss's `SECTION` directive
defaults an unqualified `section data` to a **CODE** section, unlike
`vasm`; the plain `section code`/`section data` pairing every other
`.s` file here uses is a `vasm`-specific convention that doesn't carry
over) -- only the branch-instruction encodings and the resulting code
hunk size (`gen_memtest.py`: 784 bytes total; PhxAss: 764 bytes) differ,
exactly as expected for "same program, different assembler
optimization level," not a logic bug. If you change `memtest.s`, update
`gen_memtest.py` to match (or vice versa), and re-run both builds plus
the `vamos`/`volamos` mode sweep above before trusting the result.

Re-verified for issue #68's four new modes (`uninit`/`uninitpartial`/
`written`/`cleared`): after PhxAss reported "0 errors" and "Bytes
gained by optimization: 36" (`gen_memtest.py`: 1452 bytes total;
PhxAss: 1420 bytes -- both grew from the prior 784/764 by the same
four new modes' worth of code and data), all ten command lines
(`clean`/`overrun`/`underrun`/`uaf`/`uninit`/`uninitpartial`/`written`/
`cleared`/empty/an unrecognised keyword) were run against both builds
under plain `volamos` and produced byte-identical stdout and exit code
0 in every case, and against both builds under `volamos --sanitize`:
`overrun`/`underrun`/`uaf` still reported their existing redzone/
free-quarantine violations, and the four new modes reported nothing
(expected, since `--sanitize-uninit` doesn't exist yet -- see the
"Uninitialized-read modes" section above).

Re-verified again for issue #80's `zerodep` mode: PhxAss reported "0
errors" and "Bytes gained by optimization: 42" (`gen_memtest.py`: 1824
bytes total; PhxAss: 1792 bytes -- code 746 bytes/data 882 bytes on the
PhxAss side). All eleven command lines (the prior ten plus `zerodep`)
were run against both builds under plain `volamos` and produced
byte-identical stdout and exit code 0 in every case; `zerodep` itself
printed the "zero path" line on both builds, matching the fact that
`--dirty-heap` doesn't exist yet. Both builds were also run under
`--sanitize-uninit`: `zerodep` reported one uninitialized 4-byte read
on both, at an address offset by the same fixed delta as every other
mode's report (the two builds' heap blocks land at different absolute
addresses purely because PhxAss's smaller code hunk shifts everything
after it -- same relationship documented for `overrun`/`underrun`/`uaf`
above, not a discrepancy).

## issue #65 increment 2 fixture: `stacktest`

Source: `stacktest.s`; generator: `gen_stacktest.py` (same dual
convention, shared `strmatch` dispatch idiom, and `amiga_asm.py`
assembler as `memtest.s`/`gen_memtest.py`). Added to validate
volamos's `--sanitize` mode's two **stack** detectors, on top of
`memtest`'s heap coverage (kept separate rather than growing `memtest`,
since `memtest`'s own two build paths are already in sync and this is a
distinct concern):

1. **Below-stack-pointer accesses** -- everything below the current SP
   is dead memory; reading or writing there means a program is using a
   released stack frame or overrunning downward.
2. **Return-address corruption** -- a shadow call stack records the
   return address each `JSR`/`BSR` pushes and verifies it at the
   matching `RTS`.

### What it does

Real startup (`AbsExecBase` -> `OpenLibrary("dos.library", 0)` via
`-552(a6)`, unchecked), identical command-line-cursor-in-`A2` and
`strmatch` dispatch mechanism as `memtest.s` (see that section above for
the full derivation -- copied verbatim into `stacktest.s`, not
re-derived). `A3` = dos.library base, `A4` = `ExecBase` (read but
otherwise unused -- this fixture makes no `exec.library` calls; that's
`memtest`'s job), `A6` swapped to the target library base immediately
before every `jsr` (the `exectest.s`/issue #6 convention), `A5` used as
the frame pointer for `clean`'s `LINK`/`UNLK` frames (deliberately not
`A6`, which stays reserved for library-base swapping).

### Modes and expected `--sanitize` behaviour

| mode | what it does | expected sanitizer report |
|---|---|---|
| `below` | read 1 byte at `sp-128`, without moving `sp` | below-stack-pointer **read** violation at `sp-128` |
| `smash` | `bsr` into a subroutine that overwrites its own just-pushed return address with the address of a real label, then `rts`'s | return-address-corruption violation reported at the matching `rts`, **and** the process still completes normally (see design note below) |
| `clean` | three nested `bsr`/`rts` levels, each a `link`/`unlk` frame with a local variable written and read at a fixed frame-pointer-relative displacement | **zero violations** -- ordinary, textbook-correct code |
| `pushret` | `move.l #target,-(sp)` / `rts`, the classic m68k computed-jump idiom, with **no matching `jsr`/`bsr` anywhere** | **zero violations** -- the single most important false-positive guard in this fixture; the shadow call stack must recognise an `rts` with nothing to match on the call stack as legitimate, not as corruption |
| `deep` | `bsr`-recurse 64 levels deep (each level also `movem.l`-pushes/pops `D0`, so real `SP` movement happens at every level), unwind cleanly | **zero violations** -- exercises call-stack depth bookkeeping and below-SP delta tracking under a lot of genuine, fully-balanced `SP` movement |

(no argument, or an unrecognised one) prints a usage line and exits 0.
Every mode exits `0` via a plain `rts` (`--sanitize`'s stack detectors
don't exist yet as of this writing -- this fixture and the table above
are what a future `crates/volamos/tests/` case will assert against once
they land; **not observed firing**, only reasoned about from the
program's own construction).

Run e.g. `volamos fixtures/stacktest clean` (no `-V`/`-a` needed --
nothing here touches the filesystem). Verbatim output for every mode,
from the current build:

```
$ ./target/debug/volamos fixtures/stacktest
usage: stacktest below|smash|clean|pushret|deep
$ ./target/debug/volamos fixtures/stacktest below
below: reading 128 bytes below the current stack pointer
$ ./target/debug/volamos fixtures/stacktest smash
smash: corrupting a return address, landing on valid code
$ ./target/debug/volamos fixtures/stacktest clean
clean: three nested link/unlk frames with locals
$ ./target/debug/volamos fixtures/stacktest pushret
pushret: move.l #target,-(sp) / rts, no matching bsr
$ ./target/debug/volamos fixtures/stacktest deep
deep: 64 levels of clean bsr/rts recursion
```

Every invocation above exits `0`, including `smash` -- confirming the
overwritten return address really did land on `smash_landing` rather
than falling through to the canary exit code 98 that only runs if the
overwrite silently failed.

### The `smash` design constraint

`smash`'s corrupted return address is the address of a real code label
(`smash_landing`), never garbage like `$DEADBEEF`. Overwriting a return
address with an arbitrary/invalid address would send the CPU's PC into
unmapped or nonsense memory and likely crash the run before it
finished -- useless for an automated test that wants to assert *both*
"the process ran to completion and exited 0" *and* "the sanitizer
reported a violation for the corrupted slot." Landing on a real label
keeps the *program* well-behaved while still corrupting the *return
address slot* the shadow call stack is watching -- exactly the shape the
detector needs to catch, and the only shape a fully-automated test can
assert against without also racing a segfault.

### New `amiga_asm.py` encoders

Five new `CodeBuilder` instructions, added in the same style/rigor as
their neighbours:

- `link_a`/`unlk_a` -- `LINK An,#disp16`/`UNLK An`, for `clean`'s stack
  frames.
- `move_l_imm_to_disp_a` -- `move.l #imm,<disp16>(An)`, the long-sized
  sibling of the existing `move_w_imm_to_disp_a`/`move_b_imm_to_disp_a`
  (same extension-word order: immediate first, then displacement), for
  writing a `link`-frame local.
- `move_l_codelabel_to_ind_a` -- `move.l #label,(An)`, where `label` is
  a **code** label (resolved against the CODE hunk itself, hunk 0,
  unlike every earlier `move_l_label_to_*` helper's DATA-hunk, hunk 1,
  labels). Used by `smash` to overwrite a just-pushed return address in
  place.
- `move_l_codelabel_to_predec_a` -- `move.l #label,-(An)`, same
  code-label-pointer mechanism with predecrement addressing; for `An=7`
  this is the well-known `0x2F3C <imm32>` encoding real Amiga
  trampolines use. Used by `pushret`.

Since two of these need an absolute pointer into the *code* hunk rather
than the data hunk, `CodeBuilder.resolve`/`build_hunk_executable` were
generalized (backward-compatibly -- every existing fixture generator
was re-run and produces byte-identical output, see below) to support
`HUNK_RELOC32` groups targeting more than one hunk, since the format
already supports multiple `(count, hunk, offsets...)` groups before the
terminating zero count.

**Verified byte-identical against real PhxAss's own output**, per this
issue's own requirement (same cross-check discipline as `memtest`'s
encoders). A tiny probe source exercising all five new instructions was
assembled through PhxAss under `volamos`:

```
        section code
start:
        link    a5,#-8
        move.l  #$11111111,-8(a5)
        move.l  #target,(a7)
        move.l  #target,-(a7)
        unlk    a5
        rts
target:
        moveq   #0,d0
        rts
        section data,data
dummy:
        dc.b    0
        even
```

PhxAss's code-hunk payload (32 bytes, offset `0x24` of the output file):

```
4e55 fff8 2b7c 1111 1111 fff8 2ebc 0000 001c 2f3c 0000 001c 4e5d 4e75 7000 4e75
```

`amiga_asm.py`'s `CodeBuilder` (`link_a(5,-8)`,
`move_l_imm_to_disp_a(5,-8,0x11111111)`,
`move_l_codelabel_to_ind_a(7,"target")`,
`move_l_codelabel_to_predec_a(7,"target")`, `unlk_a(5)`, `rts()`,
`moveq(0,0)`, `rts()`), run through the same `build_hunk_executable`,
produced the identical 32-byte code-hunk payload byte-for-byte:

```
4e55 fff8 2b7c 1111 1111 fff8 2ebc 0000 001c 2f3c 0000 001c 4e5d 4e75 7000 4e75
```

`4e55`=`link a5,#-8`; `2b7c`=`move.l #imm,-8(a5)` (long-size MOVE with
dest mode `d16(An)`); `2ebc`/`2f3c`=`move.l #imm,(a7)`/`move.l
#imm,-(a7)` respectively, both pointing at the same `target` offset
(`0x1c` bytes into the hunk, confirming the code-label fixup resolved
correctly); `4e5d`=`unlk a5`. Match confirmed with a byte-for-byte
Python comparison, not eyeballing.

### Regenerating

`stacktest.s` is written for, and was actually assembled with, the real
**PhxAss 4.40** assembler running *under `volamos` itself*, same
convention as `memtest.s`:

```sh
mkdir -p /tmp/phx && cp fixtures/stacktest.s /tmp/phx/
./target/debug/volamos -V work:/tmp/phx ~/amiga/PhxAss/PhxAss work:stacktest.s
cp /tmp/phx/stacktest fixtures/stacktest
```

PhxAss emits a hunk **executable** directly (no linker or `EXE/S`
switch needed, since this program has no external references).
PhxAss reported "Bytes gained by optimization: 36" for this source, no
errors.

Since PhxAss isn't part of this repo and can't be relied on in CI (or
on a machine without it fetched from Aminet), `gen_stacktest.py` (via
`amiga_asm.py`) remains the authoritative, byte-identical (for its own
instruction encodings; see below), toolchain-free build actually
committed as `fixtures/stacktest`:

```sh
python3 fixtures/gen_stacktest.py
```

**Cross-checked, not byte-identical, confirmed equivalent** -- same
relationship as `memtest`'s two builds. Both paths were built and every
mode run through `volamos` for this issue; they agree on every mode's
output and exit code (including `smash` exiting `0`, not its canary 98,
under both builds). The raw bytes differ for the same reason as
`memtest`: PhxAss's optimizer collapses several word-form `bra`/`beq`/
`bne`/`bsr` branches into short 8-bit-displacement forms that
`amiga_asm.py`'s `CodeBuilder.branch` never emits. Structurally the two
binaries are identical -- same hunk count and order
(`HUNK_HEADER`/`CODE`/`RELOC32`/`END`/`DATA`/`END`), same 90-longword
(360-byte) data hunk, and the exact same `HUNK_RELOC32` group split (2
pointers targeting hunk 0 -- the two code-label pointers `smash`/
`pushret` need -- and 12 pointers targeting hunk 1, the data hunk) --
only the code hunk's own size (`gen_stacktest.py`: 98 longwords/392
bytes; PhxAss: 90 longwords/360 bytes) differs, exactly as expected for
"same program, different assembler optimization level." If you change
`stacktest.s`, update `gen_stacktest.py` to match (or vice versa), and
re-run both builds plus the mode sweep above before trusting the
result.

## issue #71/#72 fixture: `accesstest`

Source: `accesstest.s`; generator: `gen_accesstest.py` (same dual
convention, `strmatch` dispatch idiom and `amiga_asm.py` assembler as
`stacktest`). Added for `--sanitize-lowmem` (NULL / low-memory access) and
`--sanitize-wild` (wild-pointer access), the two detectors for the bug class
Enforcer exists to catch. Each mode prints a line, does exactly one thing,
and exits `0`: noticing the bug is the sanitizer's job, not the guest's.

| mode | what it does | `--sanitize-lowmem` | `--sanitize-wild` |
|---|---|---|---|
| `clean` | `move.l 4,d0` (the `AbsExecBase` idiom), then `lib_Version` out of `ExecBase` and `dos.library` | **nothing** -- the false-positive guard that matters most | **nothing** |
| `null` | longword write through a NULL pointer, then a read at offset 8 of it | write at `0x0` and read at `0x8`, as `NULL pointer or small offset from one` | nothing |
| `vector` | byte write at `$0101` | write at `0x101`, as `exception vector table` | nothing |
| `abs4word` | **word** read at address 4 | read at `0x4` (only the *longword* read is the allowed idiom) | nothing |
| `wild` | longword read through `$AAAA4444` | nothing | read, `not backed by any memory` (`0x00aa4444` on the default 68000's 24-bit bus, `0xaaaa4444` on `--cpu 68020` or later) |
| `hardware` | word read of `VHPOSR` (`$DFF006`) | nothing | read, `hardware register window; no custom chips here` |

On the default 68000 a `move.l` store through a displacement is two word
bus cycles, so `null` shows two 2-byte writes (at `0x0` and `0x2`) at one PC;
on a 68020 or later it is one 4-byte write.

`accesstest.s` was assembled with the real PhxAss under volamos
(`-V work:<dir> PhxAss work:accesstest.s`, as for the other fixtures). PhxAss
optimises (840 bytes against the generator's 880), so the two binaries are not
byte-identical, but every mode reports the same under both. Tested in
`crates/volamos/tests/hello_cli.rs`.

## issue #58 fixture: `matchflags`

Source: `matchflags.s`; generator: `gen_matchflags.py` (same dual
convention and `amiga_asm.py` assembler as `memtest.s`/`stacktest.s`).
Added to settle a one-bit divergence between `volamos` and `vamos`
during a `MatchFirst`/`MatchNext` directory scan: `APF_DirChanged` (bit
6, value 64) in `ap_Flags` -- `volamos` sets it, `vamos` never does.
Real `dos.library`'s intent is that `dos.library` sets this flag itself
to tell the caller the reported directory has changed since the
previous call. Every earlier fixture that exercises `AnchorPath`
(there isn't one before this) would only ever scan a single, flat
directory, which can't distinguish "set once per real directory
transition" (correct) from "set on every entry" (too eager) -- there's
only one directory to have a flag about. `matchflags` scans a real
**multi-level** tree (`APF_DODIR` set, re-requested before every
`MatchNext` -- see below) specifically so the two possibilities produce
visibly different output.

### What it does

Real startup (`AbsExecBase` -> `OpenLibrary("dos.library", 0)` via
`-552(a6)`, unchecked). Takes one command-line argument (the directory
to scan), copied up to (not including) the first space/newline/NUL into
a scratch buffer (same token-copy idiom as `memtest.s`'s/`stacktest.s`'s
command parsing, without their multi-keyword dispatch); an empty/missing
argument prints a usage line and exits 0.

`AllocMem(536, MEMF_CLEAR)` (536 = 280, the fixed `AnchorPath` header
through `ap_Info`, plus a 256-byte `ap_Buf` tail) for the `AnchorPath`;
NULL exits 20. `ap_Strlen` (word at `+18`) is set to 256 so `ap_Buf`
gets filled in; `ap_Flags` (byte at `+16`) is set to `APF_DODIR` (4) so
the scan descends into subdirectories. `MatchFirst(dirarg, ap)` (`-822`);
nonzero `D0` prints "MatchFirst failed" and exits 10.

Loop: for the entry currently in `*ap`, print `flags=%ld name='%s'
buf='%s'\n` via `VPrintf` (`-954`, `D1`=format, `D2`=a small 3-longword
array built fresh each time: `ap_Flags` zero-extended from a **byte**
read at `+16` -- not a longword read -- plus `&fib_FileName`
(`ap_Info+8` == `AnchorPath+28`) and `&ap_Buf` (`AnchorPath+280`), both
computed with `lea` since they're a fixed displacement off the
`AllocMem`'d, so only known at runtime, `AnchorPath` base). Quoting the
strings (`name='%s'`) matters: a blank `fib_FileName` is itself
significant here (a volume-root `MatchFirst` report has one, per issue
#58's own Finding 1), and an unquoted empty field would be invisible in
a diff. Then re-sets `ap_Flags` to `APF_DODIR` (a plain overwrite, not a
read-modify-write OR -- ap_Flags was already read and printed for this
entry, so there's nothing else left to preserve) before calling
`MatchNext` (`-828`) again: `MatchNext` clears `APF_DODIR` itself once
consumed for a descent (see `crates/volamos-core/src/dosanchor.rs`'s
module docs), so getting a *multi-level* scan -- the entire point of
this fixture -- means re-requesting it before every call, exactly like
the NDK's own `ScanDirectories()` worked example. Loops until
`MatchNext` returns nonzero, then `MatchEnd` (`-834`), `FreeMem`s the
`AnchorPath`, and exits 0.

### Verbatim output

Test tree:

```
/tmp/mftree/a/aa/file1
/tmp/mftree/a/ab/file2
/tmp/mftree/b/file3
/tmp/mftree/file4
```

```
$ ./target/debug/volamos -V TEST:/tmp/mftree fixtures/matchflags TEST:
flags=4 name='' buf='TEST:'
flags=64 name='a' buf='TEST:a'
flags=64 name='aa' buf='TEST:a/aa'
flags=64 name='file1' buf='TEST:a/aa/file1'
flags=76 name='aa' buf='TEST:a/aa/'
flags=4 name='ab' buf='TEST:a/ab'
flags=64 name='file2' buf='TEST:a/ab/file2'
flags=76 name='ab' buf='TEST:a/ab/'
flags=76 name='a' buf='TEST:a/'
flags=4 name='b' buf='TEST:b'
flags=64 name='file3' buf='TEST:b/file3'
flags=76 name='b' buf='TEST:b/'
flags=4 name='file4' buf='TEST:file4'
flags=76 name='' buf='TEST:'
```

(exit `0`). `64` = `APF_DirChanged` alone; `76` = `64 | 8 | 4`
(`APF_DirChanged | APF_DIDDIR`, plus this fixture's own literal
`APF_DODIR` re-request still sitting in the byte, unconsumed by a pop).
Under `volamos`, `APF_DirChanged` appears **exactly once per real
directory transition** -- e.g. `b`'s three entries (only one here,
`file3`) never repeat it, and stepping sideways from the exhausted `aa`
back up and across into the sibling `ab` (`flags=4`, no `64`) does not
set it either -- never once per *entry*. A flat directory can't show
this at all (there's only one directory, so `APF_DirChanged` can only
ever fire on the very first entry or never): run for comparison against
a flat directory of three files:

```
$ ./target/debug/volamos -V TEST:/tmp/flatdir fixtures/matchflags TEST:
flags=4 name='' buf='TEST:'
flags=64 name='one' buf='TEST:one'
flags=4 name='three' buf='TEST:three'
flags=4 name='two' buf='TEST:two'
flags=76 name='' buf='TEST:'
```

(`/tmp/flatdir` containing `one`/`two`/`three`, no subdirectories --
`APF_DirChanged` fires once, on the first real child, then never again
for its two siblings, exactly as the nested tree's own siblings behave.)

```
$ ./target/debug/volamos fixtures/matchflags
usage: matchflags <dir>
$ ./target/debug/volamos -V TEST:/tmp/mftree fixtures/matchflags TEST:doesnotexist
MatchFirst failed
```

(both exit `0` and `10` respectively). This says nothing about whether
`volamos`'s "once per transition" behavior or `vamos`'s "never" is the
one matching real `dos.library` -- that's what this fixture exists to
let a real-Kickstart-hardware run (Copperline) settle.

### A real bug found while developing this fixture

`gen_matchflags.py`'s `DataBuilder.cstr()` (used by every fixture's
generator) never pads a string to an even offset the way a real
assembler's `even` directive does -- harmless for every earlier fixture,
since none of them ever took a raw address of a DATA-hunk label and
issued a real CPU long-word `move.l` into it directly (heap-allocated
pointers, the only prior target of such writes, are always aligned by
the allocator). `matchflags` is the first to do exactly that (writing
`ap_Flags`/`&fib_FileName`/`&ap_Buf` into `argarray`), so an odd-length
string placed earlier in the data hunk -- even a single added 3-byte
`cstr` -- could silently misalign `argarray` onto an odd address, and a
real 68000 long-word write there is an Address Error: the CPU stopped
with an "Illegal" opcode fault deep inside `print_entry`, at a PC that
didn't correspond to this program's own code at all. Found via
`--sanitize` (which flagged the resulting corruption as invalid heap-
redzone writes from a nonsensical PC) plus a battery of bisection micro-
fixtures narrowing it down to exactly this cause; `matchflags.s`'s own
PhxAss build was never affected, since PhxAss's `even` directives (after
every `dc.b` block) keep everything aligned automatically. Fixed with an
explicit `data.align4()` right before `dirarg`/`argarray` in
`gen_matchflags.py` -- see that call's own comment for the full
derivation.

### New `amiga_asm.py` encoder

One new `CodeBuilder` instruction: `lea_disp_a_to_a` (`lea
<disp16>(An_src),An_dest`), needed because `&fib_FileName`/`&ap_Buf` are
a fixed displacement off the `AllocMem`'d (so only known at runtime)
`AnchorPath` base -- an address to *compute*, not a DATA-hunk label a
`move_l_label_to_a`-style relocation could bake in. **Verified
byte-identical against real PhxAss's own output**: a probe source

```
        section code
start:
        lea     28(a5),a0
        lea     280(a5),a1
        rts
        section data,data
dummy:
        dc.b    0
        even
```

assembled through PhxAss under `volamos`, whose code-hunk payload (10
bytes) is `41ed 001c 43ed 0118 4e75 4e71`; `amiga_asm.py`'s
`CodeBuilder` (`lea_disp_a_to_a(0,28,5)`, `lea_disp_a_to_a(1,280,5)`)
produces the identical words `41ed 001c 43ed 0118` for the two `lea`
instructions themselves, byte-for-byte (`4e75`/`4e71` are the probe's
own `rts`/pad, not part of the encoder being checked).

### Regenerating

`matchflags.s` is written for, and was actually assembled with, the real
**PhxAss 4.40** assembler running *under `volamos` itself*, same
convention as `memtest.s`/`stacktest.s`:

```sh
mkdir -p /tmp/phxm && cp fixtures/matchflags.s /tmp/phxm/
./target/debug/volamos -V work:/tmp/phxm ~/amiga/PhxAss/PhxAss work:matchflags.s
cp /tmp/phxm/matchflags fixtures/matchflags
```

PhxAss emits a hunk **executable** directly (no linker/`EXE/S` switch
needed), reporting "Bytes gained by optimization: 20" for this source,
no errors.

Since PhxAss isn't checked into this repo (Aminet freeware living
outside it) and can't be relied on in CI, `gen_matchflags.py` (via
`amiga_asm.py`) remains the authoritative, byte-identical, toolchain-
free build actually committed as `fixtures/matchflags`:

```sh
python3 fixtures/gen_matchflags.py
```

**Cross-checked, not byte-identical, confirmed equivalent** -- same
relationship as `memtest`/`stacktest`'s two builds: both paths were
built and run through `volamos` against both the nested tree and the
flat directory above, and produce byte-identical stdout and the same
exit codes under both builds. The raw bytes differ for the same
optimization-level reason as the other two fixtures: `fixtures/
matchflags` (the toolchain-free build) is 760 bytes; PhxAss's own build
is 744 bytes. Structurally identical
(`HUNK_HEADER`/`CODE`/`RELOC32`/`END`/`DATA`/`END`) -- only
`amiga_asm.py`'s always-word-form branches (`CodeBuilder.branch` never
emits PhxAss's short 8-bit-displacement forms) account for the size
difference. If you change `matchflags.s`, update `gen_matchflags.py` to
match (or vice versa), and re-run both builds plus the tree/flat/usage/
bad-path sweep above before trusting the result.

## `linetest`: `HUNK_DEBUG` `LINE` fixture (issue #74)

Source: `linetest.s`. Built binary: `linetest`. This fixture exists
purely to carry real `HUNK_DEBUG` `LINE` blocks (source-line-to-code-
offset tables) so the loader's line-info parser has something durable
to test against — the two artefacts that motivated it (a scratch-
directory file that gets cleaned up, and the LawBreaker binary, which
can't be vendored here under Enforcer's non-commercial/no-modification
licence) don't survive as fixtures.

The program is trivial by design — same shape as `hello.s` (fake
pre-seeded `A6`, no `OpenLibrary`): it `PutStr`s a short message via
`dos.library`'s `PutStr` (`-948(a6)`), sets `D0 = 0`, and `rts`s. What
matters is *where* those three instructions sit in the source: they're
placed on deliberately spread-out, memorable lines (20, 25, 30) with
comment/blank padding between them, so the `(line, offset)` pairs
PhxAss emits are small and easy to check a test against.

### This fixture is PhxAss-only

Unlike every other fixture in this directory, `linetest` has **no**
`gen_linetest.py` and none is planned. `fixtures/amiga_asm.py` (the
toolchain-free assembler the other `gen_*.py` scripts share) has no
notion of source lines at all and cannot emit `HUNK_DEBUG` blocks —
there is nothing for it to build here that would demonstrate the thing
this fixture exists to test. A generator that produced a debug-info-
free binary would look like this repo's usual authoritative,
toolchain-free build while silently missing the entire point of the
fixture, so it's deliberately not written. `fixtures/linetest` is
committed as assembled by real **PhxAss 4.40** (Aminet freeware,
living outside this repo, not relied on in CI), same "assemble under
`volamos` itself" convention as `matchflags.s`/`memtest.s`:

```sh
mkdir -p /tmp/linetest && cp fixtures/linetest.s /tmp/linetest/
./target/release/volamos -V work:/tmp/linetest ~/amiga/PhxAss/PhxAss work:linetest.s LINEDEBUG
cp /tmp/linetest/linetest fixtures/linetest
```

PhxAss's `LINEDEBUG` command-line option is what makes it emit a
`HUNK_DEBUG` `LINE` block per section (two sections here — CODE and
DATA — so two `LINE` blocks, confirmed below). Without `LINEDEBUG` it
assembles the same program with no debug hunks at all.

### Verified binary contents

Running `./target/debug/volamos fixtures/linetest` prints `Hello from
linetest` and exits 0 — it's still a working program, not just a
debug-info carrier.

The binary is two hunks (`HUNK_CODE` then `HUNK_DATA`), each followed
by its own `HUNK_DEBUG`/`LINE` block before the hunk's `HUNK_END`,
confirmed by walking the raw hunk stream. Both `LINE` blocks record the
filename PhxAss itself saw while assembling — the **Amiga path passed
on its command line**, `work:linetest.s` — not any host path; that's
worth remembering since it won't match `fixtures/linetest.s`'s host
location.

**Code-hunk `LINE` block** (`tag=b'LINE'`, `base_offset=0`,
`name="work:linetest.s"`):

| source line | code-hunk offset | instruction |
|---|---|---|
| 20 | `0x00` | `move.l #msg,d1` |
| 25 | `0x06` | `jsr -948(a6)` |
| 30 | `0x0a` | `moveq #0,d0` |
| 31 | `0x0c` | `rts` |

**Data-hunk `LINE` block** (`tag=b'LINE'`, `base_offset=0`,
`name="work:linetest.s"`):

| source line | data-hunk offset | corresponds to |
|---|---|---|
| 33 | `0x0e` | `section data,data` (see note below) |
| 36 | `0x00` | `msg: dc.b "Hello from linetest\n",0` |
| 37 | `0x15` | `even` (alignment padding byte) |

Both blocks were read straight off the committed binary with a short
Python script walking the hunk stream for `HUNK_DEBUG` (`0x3F1`) and
decoding its payload (`base_offset:u32`, `tag:4 bytes`,
`namelen:u32` longwords, the name itself, then `(line:u32,
offset:u32)` pairs to the end of the payload) — not hand-transcribed.

**Note on the data-hunk block's first pair**: line 33 is the `section
data,data` directive itself, yet its recorded offset (`0x0e`, i.e. 14)
falls *inside* the message string rather than at the start or end of
the data hunk, and the three pairs are not offset-monotonic in line
order (33→0x0e, 36→0x00, 37→0x15). This is exactly what real PhxAss
4.40 emitted — verified via a raw hex dump of the payload bytes, not a
parsing artefact of the script above — so it's recorded here as an
observed real-assembler quirk for the `LINE`-block parser to tolerate
(don't assume offsets are sorted or that every pair maps cleanly onto
"the instruction that starts there"), not something to "fix" in this
fixture.

### Regenerating

There is no toolchain-free path for this one — see "This fixture is
PhxAss-only" above. Re-run the `LINEDEBUG` command shown there with
real PhxAss under `volamos` and re-commit `fixtures/linetest`. If you
change `linetest.s`, keep the three instructions' source line numbers
documented above in sync with the actual file (they're deliberately
memorable, not incidental), and re-verify the `(line, offset)` table
by re-dumping the rebuilt binary's `HUNK_DEBUG` blocks rather than
assuming the old table still applies.

## issue #151 fixture: `looper`

Generator: `gen_looper.py` (no hand-written `.s` source -- the entire
program is a single two-word `bra spin` back to its own label, not
worth a `.s` file of its own). Built via `amiga_asm.py`'s
`build_single_hunk_executable` rather than the usual two-hunk
CODE+DATA shape: there's no data, and (unlike every other fixture) no
startup at all -- not even `OpenLibrary` -- since the whole point is a
guest that never makes a single library call.

Used by `crates/volamos/tests/signal_e2e.rs` to prove real `SIGTERM`/
`SIGINT` delivery to the actual `volamos` binary (issue #151:
"`SIGTERM` and `SIGINT` do not stop a guest that ignores breaks"):
since `looper` never reaches a dispatched-trap boundary,
`crate::exectask::fold_pending_host_break` never runs, so it is the one
case where a *cooperative* break genuinely never arrives no matter how
long the guest runs -- exactly the scenario forced termination
(`SIGTERM`, or a second `SIGINT`) exists for. See
`crates/volamos-core/src/exectask.rs`'s module docs ("Host
`SIGINT`/`SIGTERM`" section) for the handler logic this fixture
exercises.

### Regenerating

```sh
python3 fixtures/gen_looper.py
```

No `vasm` form is given here -- there is no `.s` source to assemble.

## issue #453 fixture: `nullspin`

Generator: `gen_nullspin.py`. `looper` (above) with a single
`CLR.W $0.W` in front of the loop: one NULL-pointer write that
`--sanitize-lowmem` reports, then a spin with no library calls. Used by
`crates/volamos/tests/run_limits_e2e.rs` to show that a run stopped by
`--max-instructions` exits 97 even though the sanitizer, which would
otherwise make it 99, found something.

### Regenerating

```sh
python3 fixtures/gen_nullspin.py
```

## issue #345 fixture: `wbtest`

Takes the Workbench path of the C runtimes' startup code by hand, to
test `--workbench`. Source of truth: `gen_wbtest.py` (no vasm, like its
siblings). It:

1. exits 99 if `pr_CLI` is non-zero (a shell start);
2. `WaitPort`s on `pr_MsgPort` and `GetMsg`s the `WBStartup` message;
3. exits 98 if `sm_ArgList[0].wa_Lock` is zero;
4. prints `sm_ArgList[0].wa_Name` and, when `sm_NumArgs` is exactly 2,
   `sm_ArgList[1].wa_Name`, one per line;
5. `ReplyMsg`s the message and exits with `sm_NumArgs`.

Used by `crates/volamos/tests/workbench_e2e.rs`.

## issue #315 fixture: `rawtest`

What an interactive guest (a REPL) does to read one key, by hand, to
test `SetMode` on a terminal. Source of truth: `gen_rawtest.py` (no
vasm, like its siblings). It:

1. `SetMode(Input(), 1)` (raw input);
2. prints `READY`;
3. `Read`s one byte from `Input()`;
4. exits with that byte as its return code, **without** putting the mode
   back -- volamos must restore the terminal itself.

Used by `crates/volamos/tests/setmode_raw_e2e.rs`, which runs it on a
pseudo-terminal.

`rawbreak` (`gen_rawbreak.py`) is its sibling for the console break keys:
it switches to raw, prints `READY`, reads one byte, then exits with the
break signals pending (`SetSignal(0, 0) >> 13 & 7`: bit 0 = `Ctrl+D`, bit
1 = `Ctrl+E`, bit 2 = `Ctrl+F`). In raw mode those keys are raised as
`SIGBREAKF_CTRL_D`/`E`/`F` and are not input, so the read goes on to the
next byte. Used by the same e2e test.

`rawwait` (also from `gen_rawbreak.py`) does the same without the read:
it `Wait`s for `SIGBREAKF_CTRL_D` and exits with the signals it
received, since the console raises the break whatever the guest is
doing.

## issue #488 fixture: `rawresize`

What a full-screen program does to hear that its window was resized, by
hand. Source of truth: `gen_rawresize.py` (no vasm, like its siblings). It:

1. `SetMode(Input(), 1)` (raw input);
2. writes `CSI 12 {` ("set raw events", class 12, `IECLASS_SIZEWINDOW`);
3. prints `READY`;
4. blocks in `Read(Input(), buf, 32)` until the console reports an event;
5. checks it is the 18 bytes of a resize report, `CSI 12;0;0;0;0;0;0;0|`
   (the shape Kickstart 3.1 and 3.2 send, with an *x* and *y* that mean
   nothing), prints `RESIZED` and exits 0, or prints `BAD` and exits 10.

Used by `crates/volamos/tests/term_resize_e2e.rs`, which runs it on a
pseudo-terminal and sends the process a `SIGWINCH`.

`rawresizelate` (also from `gen_rawresize.py`) waits half a second
(`Delay(25)`) before the read, so a `SIGWINCH` sent as soon as it says
`READY` arrives while the guest is not yet waiting for input.

## issue #20 fixture: `minishell`

A stand-in for the AmigaDOS Shell, to test how `--shell` starts one
without a Kickstart ROM. Source of truth: `gen_minishell.py` (no vasm,
like its siblings). It has the layout of a Shell segment (two header
longwords, then the BCPL call-in `--shell` starts at), checks that the
startup packet in `D1` is a regular shell startup (`dp_Type` non-zero,
`dp_Res1` and `dp_Res2` zero), and replies it with `ReplyPkt`: 7 if so, 99
if not, which is the exit code. Used by `crates/volamos/tests/shell_e2e.rs`.

## `System()` local-variables fixture: `vartest`

Proves a `System()`ed command starts with a copy of its caller's local
variables (`NP_CopyVars`, default TRUE), gets none with `NP_CopyVars,
FALSE`, that `Execute()` copies them too, and that the command can't
change the caller's. Source of truth: `gen_vartest.py`
(no vasm). One program plays both parts. As the parent it sets
`VARTEST=inherited`, runs `TEST:vartest child` three times (`System()`
with no tags, `System()` with `NP_CopyVars, FALSE`, then `Execute()`),
then prints its own `VARTEST`. As the
child (command line `child`) it prints `VARTEST` or `unset`, then sets
its copy to `changed`. Expected stdout: `inherited\nunset\ninherited\ninherited\n`,
exit 0, the same as on real Kickstart 3.1 (see the generator's
docstring for the Copperline setup). Used by
`crates/volamos/tests/dosseg_e2e.rs`.

## Console-task fixture: `consoletask`

The calls clib2's Workbench startup makes for its console (issue #345):
a `GetConsoleTask()`/`SetConsoleTask()` round trip with a sentinel (nothing
opens `CONSOLE:` while it is set, as real DOS sends that open to the
console task), then clib2's own sequence: open a `CON:` window,
`SetConsoleTask()` with its `fh_Type` (which must return the old port), open
`CONSOLE:` and write to it, then `SetConsoleTask()` with the old port (which
must return the window's) and `GetConsoleTask()` again. Prints `console ok`;
the exit code is the number of checks that failed (0).
Source of truth:
`gen_consoletask.py` (no vasm). Used by `crates/volamos/tests/workbench_e2e.rs`.

## DosList fixture: `attemptlock`

`AttemptLockDosList(LDF_READ|LDF_DEVICES|LDF_VOLUMES|LDF_ASSIGNS)`, then
`NextDosEntry` and `UnLockDosList`, as bebboscp calls them (issue #538).
The exit code is 0 if the lock was granted, 1 if it returned NULL.
Source of truth: `gen_attemptlock.py` (no vasm). Used by
`crates/volamos/tests/phase3_e2e.rs`.

## `ExAll` hook fixture: `exalltest`

`ExAll` on `TEST:d` with an `eac_MatchFunc` hook (issue #522). The hook keeps files and drops
directories and any name starting with `b`; the program prints the names
kept, then `calls=N`, the number of times the hook ran. It checks the
registers the autodoc gives (`A1` the filled-in `ExAllData`, `A2` a pointer
to the type) and drops every entry if `*A2` is not `ED_TYPE`. For a `d`
holding `a.txt`, `b.dat`, `c.txt` and `sub`: `a.txt`, `c.txt`, `calls=4`.
Source of truth: `gen_exalltest.py` (no vasm). Used by
`crates/volamos/tests/exall_hook_e2e.rs`.

## Wall-clock fixture: `datetest`

Writes the guest's clock to stdout as seven big-endian longwords (28
bytes), for `--date`/`SOURCE_DATE_EPOCH` (issue #454): `DateStamp()`
(`ds_Days`, `ds_Minute`, `ds_Tick`), `Delay(5)` and `DateStamp()` again,
then `ReadBattClock()` from `battclock.resource` (seconds since
1978-01-01). With the clock frozen the two stamps are equal; with
`--date-advance` the second is later. Source of truth: `gen_datetest.py`
(no vasm). Used by `crates/volamos/tests/date_e2e.rs`.

## `console.device` library-unit fixture: `rawkeytest`

Opens `console.device` unit -1 (`CONU_LIBRARY`, no window), as the Amiga
Installer does, and calls `RawKeyConvert` through the `io_Device` it got
back (issue #425). Source of truth: `gen_rawkeytest.py` (no vasm). It
converts Shift+`h`, `i` and Shift+`1` with the default keymap, checks
that F1 (`CSI 0 ~`) into a two-byte buffer returns -1, and prints the
result: stdout `Hi!\n`, exit 0 (20, 10 or 11 for the failure it hit),
the same as on real Kickstart 3.1. Used by
`crates/volamos/tests/console_e2e.rs`.


## Terminal output fixture: `termtest`

Writes Amiga console output a host terminal can't show as it is
(issues #426/#427): single-byte CSI (`$9B`) control sequences, an
Amiga-only one (cursor off, `CSI 0 SP p`), `SO`/`SI` shifting and
Latin-1 text, in two `Write(Output(), ...)` calls that split one
sequence between them. Source of truth: `gen_termtest.py` (no vasm).
Exits 0 if each `Write` returned its own length, 10 otherwise. Used by
`crates/volamos/tests/term_e2e.rs` with `--term-escapes` and
`--term-charset`.

## Task-list fixture: `taskwalk`

Where exec lists tasks (issue #629): a child blocked in `Wait()` is on `ExecBase->TaskWait` with
`tc_State` `TS_WAIT`, one able to run is on `TaskReady` with `TS_READY`, the running task is on
neither with `TS_RUN`, and one that has ended is on neither; `FindTask("name")` finds the children.
Prints the same on a real Kickstart 3.1. Source of truth: `taskwalk.c`, built with
m68k-amigaos-gcc by `fixtures/build_taskwalk.sh`. Used by `crates/volamos/tests/task_lists_e2e.rs`.

## AHI driver host fixture: `ahihost`

The host side of an AHI audio driver, as `ahi.device` and ARI's server are for
`DEVS:AHI/volamos.audio` (issue #629): reads `DEVS:AudioModes/VOLAMOS`, opens the driver, asks
`AHIsub_GetAttr`, allocates it, starts it, plays half a second through its own
hooks (a known pattern, the third pass skipped by the pre-timer) and stops it.
Run it with `--audio-wav`; there is no real-hardware oracle for the driver itself, only AHI's
documented contract, which the fixture follows. Source of truth: `ahihost.c`, built with
m68k-amigaos-gcc by `fixtures/build_ahihost.sh`. Used by `crates/volamos/tests/audio_e2e.rs`.

## Clock fixture: `clockdelay`

What a guest sees of time while it waits (issue #629): `ReadEClock` around `Delay()`
in the main task and in a second process, rounded to 50 ms, and with the argument `exact`
the raw E-clock ticks of one `Delay(50)`. The same output on a real Kickstart 3.1; under
`--clock-mhz` the E-clock is emulated time and the waits cost the host nothing. Source of
truth: `clockdelay.c`, built with m68k-amigaos-gcc by `fixtures/build_clockdelay.sh`. Used
by `crates/volamos/tests/clock_delay_e2e.rs`.

## Public-port fixture: `publicports`

`AddPort`, `FindPort` and `RemPort` (issue #629, ARI's server asks `FindPort` whether
it is already running): two ports of one name at different priorities and one of another,
what `FindPort` returns for each (the higher priority first, case-sensitive), a message
`PutMsg`'d to a port found by name, a lookup from a second process, and the lookups
after each `RemPort`. Prints one line per step, the same on a real Kickstart 3.1.
Source of truth: `publicports.c`, built with m68k-amigaos-gcc by
`fixtures/build_publicports.sh`. Used by `crates/volamos/tests/publicports_e2e.rs`.

## Guest-handler fixture: `guesthandler`

A program that is the DOS handler for a `FileHandle` of its own (issue
#611): it makes a `MsgPort` and a handle whose `fh_Type` is that port and
`fh_Arg1` is the address of its own `Input()` handle, starts a child process that calls `Write`, `Read`,
`WaitForChar`, `SetMode` and `Close` on it, and answers the packets with
`ReplyPkt()`. Prints what each call returned and what the handler saw
(`child: Write=5 Read=7 "ABCDEFG" ...`), the same output on a real Kickstart
3.1. With the argument `system` its client runs `SystemTagList("guesthandler emit")`
with the handle as `SYS_Input`/`SYS_Output` (the command prints `emitted` and returns 7),
and it prints the return code and what the handler was written
(run it from the fixtures directory). With the argument `self` it `Write`s to the handle in the task that
serves it, which volamos reports as a deadlock (do not run that on a real
system). Source of truth: `guesthandler.c`, built with m68k-amigaos-gcc by
`fixtures/build_guesthandler.sh`. Used by
`crates/volamos/tests/guest_handler_e2e.rs`.

## Debugger fixture: `gdbdemo`

A C program with debug information, for gdb to debug under
`--gdbserver` (issue #444): a function to break in and return from, a
data and a BSS variable to print, a `dos.library` call (`PutStr`) made
straight from `main()` to step over, and a `printf()`. Prints
`starting` and `total=18 uninitialized=6`, exit 0.

Source of truth: `gdbdemo.c`. Unlike the other fixtures it has no
generator: its point is the DWARF debug information and the three
hunks (code, data, BSS) that a compiler and linker produce, so it is
built with m68k-amigaos-gcc 16.2 by `fixtures/build_gdbdemo.sh` (`-g -O0
-m68000 -mcrt=nix20`, run in `fixtures/` so that the debug information
names `gdbdemo.c` without a path). Used by
`crates/volamos/tests/gdbserver_gdb_e2e.rs`, which needs an
`m68k-amigaos-gdb` and is ignored by default for that.

## Two code hunks: `multihunk`

`gen_multihunk.py` (no assembler: the point is the shape) writes a hunk
executable with **two code hunks**, each with a `LINE` block and a
`HUNK_SYMBOL`: `main`, which calls `helper` through a `HUNK_RELOC32`, and
`helper` in the second hunk. `multihunk.s` is the source the `LINE` blocks
name (their line numbers are the ones in it), for gdb to show. It exits 0.
`crates/volamos/tests/gdbserver_e2e.rs` and `gdbserver_gdb_e2e.rs` use it to
check that `--gdbserver` gives gdb the symbols of both hunks.

## Profiling fixture: `proftest`

`gen_proftest.py` (no assembler: the point is the counts) writes a hunk
executable with a loop and nested calls, `HUNK_SYMBOL` names and a `LINE`
block, for `--profile` and `--coverage` (issue #456): `start` loops three
times calling `func_a`, which calls `func_b`. It runs 27 instructions --
`start` 12, `func_a` 9 (three calls of three), `func_b` 6 (three calls of
two) -- and `func_a` costs 5 a call all told. The lines the block names are
`start` 10-15, `func_a` 20-22 and `func_b` 30-31 of `WORK:proftest.s`, which
is not a file in this directory (the generator's header comment lists the
source). It exits 0. `crates/volamos/tests/profile_e2e.rs` checks every
count.

## SAS/C link-map fixture: `sasc_statics`

`sasc_statics.c` and `sasc_statics2.c` built with the real SAS/C 6.58 (`sc
DEBUG=FULL NOLINK` for each, then `slink` with `ADDSYM` and `MAP
sasc_statics.map H`), and the map `slink` wrote. Module 1 exports a BSS
variable (`e1`) and has a `static` in BSS (`z1`) and one in data (`d1`);
module 2 has two `static`s (`z2` in BSS, `d2` in data) and exports nothing, so
no symbol says where its data and BSS are. `--gdbserver` places them from the
map beside the program (`userdocs/SAS-C-Debug-Format.md`). Exits 0. Source of
truth: the two `.c` files, built with SAS/C itself, under volamos, with `WORK:`
assigned to `fixtures/` so the debug information names `WORK:sasc_statics.c`;
there is no generator. Used by `debugelf`'s tests and, with an
`m68k-amigaos-gdb`, by `crates/volamos/tests/gdbserver_gdb_e2e.rs`.

## SAS/C anonymous types fixture: `sasc_anon`

`sasc_anon.c` built and linked with the real SAS/C 6.58 (`sc DEBUG=FULL`,
`slink ... ADDSYM`), for the structures and unions with no tag inside
others that the `SRC6` block writes inline in their member chains
(`userdocs/SAS-C-Debug-Format.md`): a `union` with an anonymous structure and
union in it, and a `struct` with an anonymous union that has an anonymous
structure in it, an anonymous structure and an anonymous enumeration, with
members after them, as globals (BSS) and as locals of `main()`. Prints
`65538 5` and exits 0. Source of truth: `sasc_anon.c`, built with SAS/C itself
under volamos with `WORK:` assigned to `fixtures/` so the debug information
names `WORK:sasc_anon.c`; there is no generator. Used by
`crates/volamos/tests/gdbserver_gdb_e2e.rs`, which needs an
`m68k-amigaos-gdb` and is ignored by default for that; the decoder's own unit
tests use the `SRC6` blocks of smaller programs
(`crates/volamos-core/src/sasc_testdata.rs`).

## SAS/C incomplete types fixture: `sasc_incomplete`

`sasc_incomplete.c` built and linked with the real SAS/C 6.58 (`sc DEBUG=FULL`,
`slink ... ADDSYM`), for pointers to a `struct`, a `union` and an `enum` that
are declared and not defined (`userdocs/SAS-C-Debug-Format.md`), as a global, a
member, a parameter and a local, with a `struct` declared first and defined
later. Prints `2` and exits 0. Source of truth: `sasc_incomplete.c`, built
with SAS/C itself under volamos with `WORK:` assigned to `fixtures/`; there is
no generator. Used by `crates/volamos/tests/gdbserver_gdb_e2e.rs`, which
needs an `m68k-amigaos-gdb` and is ignored by default for that.

## SAS/C debug fixture: `sasc_debug`

`sasc_debug.c` built and linked with the real SAS/C 6.58 (`sc DEBUG=FULL`,
`slink ... ADDSYM`), for `--gdbserver` to give gdb its line numbers,
functions, parameters, locals and file-scope variables (the `SRC6`
block: see `userdocs/SAS-C-Debug-Format.md`). A `static` function
`triple()` with a parameter and a local, called three times from a loop in
`main()`, and a `printf()`; a data global, a BSS global, a structure, a
`static` in BSS and one in a function; `scoped()`, with a local typedef and
structure and a block that declares a variable of its own; and a
`struct rec` in `main()` with
an array, a typedef, a union, bit-fields (and an initialised one with a
negative field), an enumeration, a function pointer, a `void *` and a
`char **` among its members, read through `look()`. Prints `total=9`, exit 0
(the return value checks that the globals and the structure ended with the
values they should). The binary includes SAS/C's startup
code and library, as a compiler's output does.

Source of truth: `sasc_debug.c`, built with SAS/C itself (under volamos,
with `WORK:` assigned to `fixtures/`, so the debug information names
`WORK:sasc_debug.c`). There is no generator. Used by
`crates/volamos/tests/gdbserver_gdb_e2e.rs`, which needs an
`m68k-amigaos-gdb` and is ignored by default for that.

## issue #461 fixture: `addtask`

Source: `addtask.s` (vasm only, no `gen_*.py`). amiga.lib's
`CreateTask()` spelled out in assembly -- `AllocEntry` of a `MemList`
holding the `struct Task` and the stack, `tc_SPReg`/`tc_SPLower`/
`tc_SPUpper` set up, `NewList(&tc_MemEntry)` + `AddHead` of the
`MemList`, then `AddTask(task, entry, NULL)` -- used twice: a child that
increments a counter, `Signal`s the main task and returns into exec's
default finaliser, and a child that does the same and then parks in
`Wait(0)` until the main task `RemTask`s it. The main task `Wait`s for
each handshake, as devsoak's `workers_start()` does for its
`CreateTask()` workers, and checks the counter after each. Prints
`addtask ok` and exits 0; any failing step prints `ERR` and exits 1-4
(no signal, no task, counter wrong after the first child, counter wrong
after the second). `crates/volamos/tests/addtask_e2e.rs` runs it plain
and under `--sanitize`.

### Regenerating

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/addtask fixtures/addtask.s
```

## issue #461 fixture: `iotest`

Source: `iotest.s` (vasm only, no `gen_*.py`). Exec's device I/O
against `timer.device`, step by step, each failing step printing `ERR`
and exiting with its own code (the list is in the source's header):
`SendIO` of a command that completes at once is replied to the reply
port; `DoIO` and amiga.lib's `BeginIO` (a jump through `io_Device`-30)
with `IOF_QUICK` complete `TR_GETSYSTIME` without a message; `BeginIO`
with `io_Flags` 0 is replied; a `TR_ADDREQUEST` through `BeginIO` stays
asynchronous even with `IOF_QUICK`, as on real `timer.device`; `CheckIO` before and after a `TR_ADDREQUEST` completes;
`AbortIO` of a pending request through exec and through the device's
`-36` vector (`WaitIO` returns `IOERR_ABORTED` at once), and of a
completed one (no effect); requests in flight from the main task and an
amiga.lib-`CreateTask`-style child at once, each port's replies arriving
shortest first; and a `Delay` after a `WaitIO` that slept, which must
still take its full time. Prints `iotest ok` and exits 0.
`crates/volamos/tests/iotest_e2e.rs` runs it plain, with `--no-jit` and
under `--sanitize`.

### Regenerating

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/iotest fixtures/iotest.s
```

## issue #461 fixture: `scsitest`

Source: `scsitest.s` (vasm only, no `gen_*.py`). Opens `scsi.device` on the
unit named by its first argument character, reads block 1 and checks it
starts with `VOLA`, then writes it to block 2. The exit code says how far
it got: 0 for success, the `io_Error` of a failed `OpenDevice` (32 no such
unit, 50 no board), 21 or 22 for a failed or wrong read, or the `io_Error`
of a failed write (28 write protected).
`crates/volamos/tests/disk_e2e.rs` runs it against image files made for
the test.

### Regenerating

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/scsitest fixtures/scsitest.s
```

## issue #461 fixtures: `removabletest`, `tdeject`

Sources: `removabletest.s` and `tdeject.s` (vasm only, no `gen_*.py`).

`removabletest` drives a removable `scsi.device` unit 0 through exec: it
leaves a change interrupt (`addq.l #1,(a1); rts`) with `TD_ADDCHANGEINT`,
ejects, checks that the interrupt ran and that a read now fails with
`TDERR_DiskChanged`, inserts, checks that it ran again, removes it with
`TD_REMCHANGEINT` and ejects once more. With the argument `x` the ejects
and inserts are `Execute("TEST:tdeject scsi.device 0")`, a nested run.
Exit 0, or the number of the step that failed.

`tdeject scsi.device UNIT` toggles a removable unit's media (eject if a
disk is in, load if not), which is what devsoak's `-R -H "tdeject
scsi.device 0"` needs. It exits with `TD_EJECT`'s `io_Error` (20 on a fixed
unit), 5 with no argument, or a failed `OpenDevice`'s error.
`crates/volamos/tests/disk_e2e.rs` runs both.

### Regenerating

```sh
vasmm68k_mot -Fhunkexe -nosym -o fixtures/removabletest fixtures/removabletest.s
vasmm68k_mot -Fhunkexe -nosym -o fixtures/tdeject fixtures/tdeject.s
```

## `relreloc32`

Source: `relreloc32.s`, linked with vlink. A data hunk holds a PC-relative
longword pointing into another data hunk, which vlink writes as
`HUNK_RELRELOC32` in the 16-bit layout of `HUNK_RELOC32SHORT`, the layout
AmigaOS's `LoadSeg` reads in a load file. The program exits 0 when the
loader made the longword the distance to its target, 10 when it subtracted
the hunk's address instead of the longword's, and 20 otherwise. The
committed binary exits 0 on Kickstart 3.0, 3.1 (exec 40.10) and 3.2, and
on AmigaOS 3.2.3 (Kickstart 47.115). Kickstart 2.05 doesn't load it ("bad
loadfile hunk"), nor do 2.05 to 3.2 with the block in `HUNK_RELOC32`'s
32-bit layout.
`crates/volamos/tests/hello_cli.rs` runs it.

### Regenerating

```sh
vasmm68k_mot -quiet -Fhunk -o relreloc32.o fixtures/relreloc32.s
vlink -bamigahunk -s -o fixtures/relreloc32 relreloc32.o
```

## Geiger's test programs: `geiger/`

`geigerchain`, `geigerchain-nofp` and `geigerspin`, built from the test
programs of [tinic/geiger](https://github.com/tinic/geiger), a sampling
profiler for real Amigas, at commit
`5132e330f85c1636708065983a35051749ea6257` (MIT, `geiger/LICENSE`;
`geigerspin.c` differs only in including `compat.h` from its own directory;
their comments still name Geiger's Makefile and its `geiger-report` checks,
which are not here).
They were written to prove a profiler on a program that is not part of it, so
they are an oracle for `--profile` that nothing in this repository wrote:

- `geigerchain N=1000` runs `main -> chain_outer_a -> chain_mid -> chain_leaf`
  and `main -> chain_outer_b -> chain_leaf`, 20 rounds each, doing the same
  work in the leaf; `-nofp` is the same without frame pointers.
- `geigerspin SCALE=1` runs three assembly kernels with no calls in them, a
  two, a three and a five instruction loop, for 2 700 000, 900 000 and 220 000
  turns, then 120 000 `Forbid()`/`Permit()`. (Its `RANGES=` option writes
  where the kernels are, for Geiger's checker; `--profile` needs no such file.)

Used by `crates/volamos/tests/geiger_oracles_e2e.rs`, which checks the call
graph, the instruction counts and, on a 68000, the cycles against the MC68000
User's Manual's timings. Rebuild with `fixtures/geiger/build.sh` (needs
m68k-amigaos-gcc, which `CC` names if it is not on the `PATH`).

## Disk-device fixtures: `testdev` and `devclient`

`testdev` is a hand-authored `RTF_AUTOINIT` `NT_DEVICE` (`testdev.s`, vasm),
installed as `DEVS:test.device` to test `OpenDevice` loading a device from disk
(issue #629): unit 0 opens (counting openers, setting `io_Device`), any other unit
is refused with `IOERR_OPENFAIL`, and `Close` hands back the segList on the last
close. `testdev` also does I/O (`CMD_ECHO`, `CMD_HOLD`, `CMD_RELEASE`, and `AbortIO` of a held
request), which `devio` (`devio.c`) drives with `DoIO`, `SendIO`, `WaitIO`, `CheckIO`,
`AbortIO` and a `DoIO` that blocks until a second process releases it. `devclient`
(`devclient.c`) opens it twice, has a unit refused, closes it,
checks it left `DeviceList`, loads it again and opens a device that is not there,
printing `<step>: ok` for each. Build both with `build_testdev.sh`; see
`crates/volamos/tests/disk_device_e2e.rs`.

## Redirection fixtures: `sysredir` and `redirchild`

`redirchild` prints its arguments (`args: [a] [b]`), copies its standard input to its
standard output with an `in: ` prefix, writes `err` to its error stream and exits with the
number of input lines. `sysredir MODE COMMAND...` runs COMMAND with `SystemTagList`
(`sync` or `async`) or `Execute` (`execute`) and prints the result. Together they test
redirection in the command string (issue #637; `crates/volamos/tests/system_redirect_e2e.rs`).
Build with `build_redirect.sh`.
