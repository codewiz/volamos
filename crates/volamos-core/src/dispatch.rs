//! Fake AmigaOS library jump tables, trap dispatch, and the top-level
//! [`Runtime`] that ties CPU + memory + dispatch together to run a loaded
//! guest program to completion.
//!
//! # Jump-table mechanics
//!
//! Real AmigaOS libraries are called through a base pointer (conventionally
//! held in `A6`) plus a negative offset, the "LVO" (library vector offset):
//! `jsr LVOFoo(a6)`. The library's jump table lives just *below* its base
//! pointer, one `JMP` instruction per vector, walking downward as offsets
//! get more negative.
//!
//! `volamos` doesn't implement real AmigaOS libraries; instead it fakes
//! just enough of the jump table to intercept the LVOs a guest program
//! actually uses. [`LibraryTable::register`] writes a single A-line opcode
//! word (`0xA000 | slot`, where `slot` is a small integer identifying which
//! handler to run) at `base + lvo` in guest memory. Because the `m68k`
//! backend surfaces A-line opcodes as [`StopReason::Trap`] rather than
//! taking a hardware exception (see `backend.rs`), the flow at run time is:
//!
//! 1. Guest does `jsr -948(a6)` (e.g. `PutStr`). This is an ordinary `JSR`
//!    instruction: the CPU core pushes the return address onto the guest
//!    stack (`A7`) and jumps to `a6 - 948`, all in guest-visible state,
//!    with no host involvement.
//! 2. The word at that address is the A-line opcode [`LibraryTable`]
//!    planted there. The CPU core can't execute it, so `step`/`run`
//!    returns `StopReason::Trap(TrapInfo { kind: ALine { opcode }, pc })`,
//!    where `pc` is the address of the trapping word (i.e. `a6 - 948`
//!    itself).
//! 3. The host ([`Runtime::run`]) decodes `slot` from the low 12 bits of
//!    `opcode`, looks up the registered handler, and calls it. The handler
//!    reads arguments from guest registers/memory, does its (host-side)
//!    work, and writes a result back to `D0` — exactly like a real library
//!    function would on return.
//! 4. The host then performs the `RTS` *itself*, in host code: it pops the
//!    return address the guest's original `JSR` pushed off of `A7`, sets
//!    `PC` to it (through [`Cpu::set_pc`], which also invalidates the
//!    backend's prefetch queue), and bumps `A7` by 4. Execution resumes in
//!    the guest exactly as if the library call had really run and
//!    returned.
//!
//! No real code ever executes at the trapped address; the A-line word is
//! purely a signal to the host. Adding another library call later is just
//! another [`LibraryTable::register`] call with a different base/LVO/
//! handler — no new mechanism required.
//!
//! # Clean exit
//!
//! [`Runtime::new`] arranges the initial guest stack so the very first
//! return address on it (the one the program's outermost `rts` will pop)
//! is [`EXIT_STUB_ADDR`], a sentinel inside the reserved low region that
//! also holds a trapping opcode. When a trap's `pc` equals
//! `EXIT_STUB_ADDR`, [`Runtime::run`] treats it as program termination
//! rather than a library call: it reads `D0` as the guest's process exit
//! code and stops, without trying to dispatch or perform a synthetic RTS
//! (there's nothing to return to).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::Write;
use std::time::Instant;

use crate::backend::{TRAP_TABLE_BASE, TRAP_TABLE_END};
use crate::bsdsocket::BsdSocketState;
use crate::cpu::{AddressRegister, Cpu, DataRegister, StopReason, TrapKind};
use crate::dosfile::DosState;
use crate::exectask;
use crate::guestmem::{DEFAULT_STACK_SIZE, GuestHeap, MIN_STACK_SIZE, read_c_string};
use crate::lvos::{LvoEntry, find_by_lvo, find_by_name};
use crate::memory::AddressSpace;
use crate::taskswitch::{SUPERVISOR_STACK_BYTES, TaskScheduler};
use crate::vfs::{ResolveMode, Vfs};

/// Number of distinct handler slots representable in an A-line opcode's
/// low 12 bits (`0xA000`..=`0xAFFF`). One slot is reserved for the exit
/// sentinel, so [`LibraryTable::register`] can hand out at most
/// `MAX_LIBRARY_SLOTS - 1` library-call slots.
pub const MAX_LIBRARY_SLOTS: u16 = 0x1000;

/// The slot index (and low 12 bits of the opcode word) reserved for the
/// exit stub. Not available to [`LibraryTable::register`].
const EXIT_SLOT: u16 = MAX_LIBRARY_SLOTS - 1;

/// The slot index reserved as the "no handler registered" sentinel.
/// [`Runtime::new`] prefills the *entire* reserved jump-table region with
/// this opcode before registering any real handlers and before writing
/// the exit stub, so a `jsr`/`jmp` through any LVO nobody registered
/// still traps cleanly (as [`DispatchError::UnknownCall`]) instead of
/// falling through to whatever garbage bytes happen to be at that
/// address. Not available to [`LibraryTable::register`].
const UNKNOWN_SLOT: u16 = 0;

/// The slot index reserved for the shared fake-library-vector handler
/// (see [`fake_lib_vector_handler`] and the "vamos escape hatch" module
/// docs). Exactly one handler instance serves *every* auto-created fake
/// library's entire jump table: [`open_library_handler`] writes this
/// same opcode word (`0xA000 | FAKE_LIB_SLOT`) across the whole reserved
/// block it carves out of the guest heap for a new fake library, and the
/// handler resolves which library/offset a given call landed on from
/// [`HandlerContext::pc`] via [`LibraryRegistry::resolve_fake`]. Not
/// available to [`LibraryTable::register`].
const FAKE_LIB_SLOT: u16 = MAX_LIBRARY_SLOTS - 2;

/// The slot index reserved for the trampoline primitive's continuation
/// stub (see [`ContinuationStack`] and [`CONTINUATION_STUB_ADDR`]). Like
/// [`FAKE_LIB_SLOT`], bound once via `register_fixed_slot` rather than
/// handed out by [`LibraryTable::register`]'s counter -- there is only
/// ever one continuation-stub address, so only one opcode word is ever
/// written for it (at [`Runtime::new`] time), unlike `FAKE_LIB_SLOT`
/// which gets rewritten across many fake libraries' jump-table blocks.
/// Not available to [`LibraryTable::register`].
const CONTINUATION_SLOT: u16 = MAX_LIBRARY_SLOTS - 3;

/// The slot index reserved for the `--uae-debug` uaelib trap at
/// [`crate::uaelibdebug::UAELIB_ADDRESS`], bound only when that flag is
/// on ([`Runtime::enable_uaelib_debug`]). Not available to
/// [`LibraryTable::register`].
const UAELIB_SLOT: u16 = MAX_LIBRARY_SLOTS - 4;

/// The slot index reserved for the task-exit stub at
/// [`TASK_EXIT_STUB_ADDR`] (issue #121): like [`CONTINUATION_SLOT`],
/// one fixed address shared by every `CreateNewProc` child task's
/// initial stack (and every `AddTask` task's whose `finalPC` is NULL,
/// issue #461), bound once via `register_fixed_slot`. Not available
/// to [`LibraryTable::register`].
const TASK_EXIT_SLOT: u16 = MAX_LIBRARY_SLOTS - 5;

/// The slot index reserved for the stub a `tc_Launch` hook returns to
/// ([`LAUNCH_RETURN_STUB_ADDR`], issue #615). Bound once via
/// `register_fixed_slot`. Not available to [`LibraryTable::register`].
const LAUNCH_RETURN_SLOT: u16 = MAX_LIBRARY_SLOTS - 6;

/// The slot index reserved for `ex_LaunchPoint`, exec's context-restore
/// routine ([`LAUNCH_POINT_STUB_ADDR`], issue #615). Bound once via
/// `register_fixed_slot`. Not available to [`LibraryTable::register`].
const LAUNCH_POINT_SLOT: u16 = MAX_LIBRARY_SLOTS - 7;

/// Size in bytes of the jump-table block [`open_library_handler`] carves
/// out of the guest heap for each newly auto-created fake library.
/// Generous (matches [`crate::backend::TRAP_TABLE_SIZE`]) so any
/// plausible LVO offset a real program might use lands inside it; a
/// `jsr`/`jmp` at an offset beyond this falls outside the prefilled
/// block and reads whatever the heap allocator happened to put there
/// next -- a known limitation worth revisiting if a future fixture ever
/// hits it.
const FAKE_LIB_JUMP_TABLE_SIZE: u32 = 0x1000;

/// Library names that ship as a standard, mandatory part of every
/// Workbench 3.1 install (`LIBS:` on the Workbench/HD disk), even though
/// they aren't ROM-resident. Real `OpenLibrary` for one of these
/// virtually never fails on a real V40 system -- unlike a genuinely
/// optional/third-party disk library (this runtime's [`Vfs`] test
/// fixtures don't vendor Commodore/Hyperion's copyrighted binaries, so
/// there's no real file to check for anyway) -- so [`open_library_common`]
/// treats these the same as the ROM-resident set: a fake base is always
/// created, regardless of `Vfs` state.
///
/// The math libraries here are software-only (no physical FPU required
/// to use them, hence "provides transcendental math functions" is a
/// distinct claim from "requires a 68881/68882") -- found while running
/// the real `PhxAss` assembler, which unconditionally `OpenLibrary`s
/// `mathtrans.library` and, on real hardware, never needs to handle it
/// being absent.
///
/// `graphics.library` joined this list after the real Aminet `lha`
/// binary (`c/lha`, SAS/C-linked) turned out to `OpenLibrary` it
/// unconditionally at startup, right alongside `intuition.library` --
/// even for a plain CLI archive listing, before looking at its own
/// argv. Disassembly showed why: `lha`'s startup walks a fixed
/// `{name, version}` table opening `dos.library`/`utility.library`/
/// `intuition.library`/`graphics.library` in that order so it can show
/// an `EasyRequest` on failure, and Intuition's own requesters need
/// `graphics.library` to allocate a RastPort even for a text-only
/// dialog. No LVOs are registered for it (nothing in this runtime's
/// corpus has called an actual `graphics.library` function yet); this
/// only gets `OpenLibrary` itself past the "library not found" gap --
/// same fake-stub jump table every other unregistered
/// [`open_library_common`] fallback gets, so a real call still traps
/// loudly with a named diagnostic instead of silently misbehaving.
///
/// `gadtools.library` joined the same way, one step later in the same
/// `lha` startup table (the fifth and last entry, right after
/// `graphics.library`) -- another real, standard 2.0+ Workbench library
/// (ships in `LIBS:` on every real install), also with no LVOs
/// registered here yet.
const STANDARD_WORKBENCH_LIBRARIES: &[&str] = &[
    "mathtrans.library",
    "mathieeesingbas.library",
    "mathieeesingtrans.library",
    "mathieeedoubbas.library",
    "mathieeedoubtrans.library",
    "mathffp.library",
    "locale.library",
    "intuition.library",
    "graphics.library",
    "gadtools.library",
    // ROM-resident on every real Kickstart (graphics.library's own
    // clipping companion) -- found via the real DiskSpeed 4.2
    // benchmark, which opens it for its GUI. No LVOs registered; calls
    // into it hit the fake-library diagnostic path.
    "layers.library",
    // ROM-resident on 3.x -- it isn't on a Workbench 3.1.4 install disk's
    // LIBS: at all, so the disk-library path can only ever answer NULL
    // for it, and a guest reads that as a broken Kickstart: the real
    // BindDrivers opens dos.library, expansion.library and then this,
    // and used to die on the NULL with no output at all. Now a real
    // base (ICON_LIBRARY_BASE) with the calls crate::icon can answer
    // truthfully; the rest still fail loudly by name.
    "icon.library",
    // ROM-resident on every 3.x Kickstart, and on no LIBS: (issue #462):
    // a real base (KEYMAP_LIBRARY_BASE) whose four calls are all
    // implemented, over real struct KeyMaps -- see crate::keymap.
    "keymap.library",
];

/// The `Vfs` volume name a `--libs-dir` override directory is mounted
/// onto (see [`Runtime::enable_libs_dir_override`]). Internal-only --
/// never a real Amiga volume name a guest program would reference
/// itself -- so it's deliberately not a legal-looking one; chosen only
/// to be distinct from anything a real `-V`/`-a` could plausibly name.
pub const LIBS_DIR_OVERRIDE_VOLUME: &str = "VOLAMOSLIBSOVERRIDE";

/// The libraries no file replaces, from `--libs-dir` or from `LIBS:`: the two
/// this runtime is itself built around. The `Libs:` of an AmigaOS 3.2
/// installation can hold both, as Kickstart modules for `LoadModule` to put
/// in place of older ROM ones, and a real `dos.library` run here ends in
/// `Alert(0x87000000)`, having no booted Kickstart around it (issue #707).
const BUILT_IN_ONLY_LIBRARIES: [&str; 2] = ["dos.library", "exec.library"];

/// Whether the file `name`, a path or not, would be one of the libraries that
/// only volamos itself provides (`dos.library`, `exec.library`). In any case,
/// as AmigaDOS finds files by name in any case.
pub fn is_built_in_only_library(name: &str) -> bool {
    let leaf = crate::execlib::leaf_name(name);
    BUILT_IN_ONLY_LIBRARIES
        .iter()
        .any(|library| leaf.eq_ignore_ascii_case(library))
}

/// Guest address of the exit sentinel: the last word inside the reserved
/// jump-table region, deliberately kept clear of any library base's
/// negative-offset range (all real library bases used here sit at or
/// below [`DOS_LIBRARY_BASE`], well short of this address).
pub const EXIT_STUB_ADDR: u32 = TRAP_TABLE_END - 4;

/// Fake `dos.library` base address. Chosen so that every LVO this runtime
/// currently emulates (`PutStr` at -948) lands inside the reserved
/// low-memory region `[`TRAP_TABLE_BASE`, `TRAP_TABLE_END`)`, comfortably
/// below [`EXIT_STUB_ADDR`].
pub const DOS_LIBRARY_BASE: u32 = 0x0C00;

/// `dos.library`'s `PutStr` LVO (library vector offset): -948, i.e.
/// `_LVOPutStr`.
pub const LVO_PUTSTR: i32 = -948;

/// Fake `exec.library` base address (T12). AmigaOS convention puts the
/// running system's `SysBase`/`ExecBase` pointer at absolute guest
/// address 4 ([`ABS_EXEC_BASE_ADDR`]); this is the value stored there.
///
/// # Reserved-region memory map
///
/// The reserved region is `[`TRAP_TABLE_BASE`] (`0x0400`),
/// [`crate::backend::TRAP_TABLE_END`]) (`0x4404`), above the exception
/// vector table, which belongs to the guest (issue #414). Within it:
///
/// ```text
/// 0x0000 .. 0x0004   (unused: vector 0, the reset stack pointer)
/// 0x0004 .. 0x0008   AbsExecBase: holds EXEC_LIBRARY_BASE (u32), the
///                     value a real program reads via `move.l 4,a6`.
///                     Vector 1's slot, as on a real Amiga, where
///                     Kickstart overwrites the reset PC with ExecBase.
///                     Not a jump-table entry -- never executed. A guest
///                     that writes vector 1 (or 0) overwrites it, as it
///                     would on hardware; the runtime relies on guests
///                     leaving it alone.
/// 0x0008 .. 0x0400   the m68k exception vector table for vectors 2-255,
///                     the guest's. Vectors 2-63 but 24-31 hold exec's
///                     trap entry stubs (TRAP_ENTRY_STUBS_ADDR), the rest
///                     zero, never trap opcodes (the "unknown call"
///                     prefill sweep starts at TRAP_TABLE_BASE), so a
///                     guest program that installs its own handler here
///                     (a real, common idiom -- e.g. probing for an FPU
///                     by executing a real F-line instruction and
///                     catching the resulting exception) gets genuine
///                     68000 exception semantics via
///                     `Cpu::take_hardware_exception`, not a bogus jump
///                     into this runtime's own unrelated trap-table
///                     bytes. That covers every vector the 680x0 family
///                     defines (0-63), including 48-55 (the FPU
///                     exceptions), which the real `68040.library`/
///                     `68060.library` fill with their FPSP handlers,
///                     and the user vectors 64-255, which a program is
///                     entitled to use. Nothing of the runtime's may
///                     live there: the continuation and task-exit stubs
///                     once sat at `0xC4`/`0xC6`, and the library's
///                     handler pointers overwrote them; the rest of the
///                     runtime's structures sat in `0x100..0x400` until
///                     this layout.
/// 0x0400 .. 0x0480   TRAP_ENTRY_STUBS_ADDR: one ILLEGAL word per
///                     exception vector, which the vectors' slots point
///                     at, for exec's trap handling (tc_TrapCode)
/// 0x0480 .. 0x0500   unused headroom
/// 0x0500 .. 0x0504   CACHE_BITS_ADDR: a plain guest-memory `u32` cell
///                     holding the current `CACRF_*` cache-control
///                     bits (`crate::execmem`'s `CacheControl` handler
///                     reads/writes it directly) -- guest memory is the
///                     single source of truth for this, same
///                     "no separate host-side mirror" convention
///                     `crate::exectask`'s module docs establish for
///                     task/signal state.
/// 0x0504 .. 0x0506   CONTINUATION_STUB_ADDR: a single A-line opcode
///                     word bound to CONTINUATION_SLOT -- the trampoline
///                     primitive's fixed "resume here after a
///                     trampolined guest subroutine's rts" address. See
///                     ContinuationStack's docs for the full mechanism.
/// 0x0506 .. 0x0508   TASK_EXIT_STUB_ADDR: a single A-line opcode word
///                     bound to TASK_EXIT_SLOT -- every CreateNewProc
///                     child task's initial stack return address (issue
///                     #121). See crate::taskswitch's module doc.
/// 0x0508 .. 0x050A   LAUNCH_RETURN_STUB_ADDR: an A-line opcode word bound
///                     to LAUNCH_RETURN_SLOT -- the two return addresses a
///                     tc_Launch hook finds on its stack (issue #615). See
///                     crate::execlaunch.
/// 0x050A .. 0x050C   LAUNCH_POINT_STUB_ADDR: an A-line opcode word bound
///                     to LAUNCH_POINT_SLOT -- ex_LaunchPoint, exec's
///                     context-restore routine, whose address is at
///                     ExecBase +560 (issue #615).
/// 0x050C .. 0x0600   unused headroom
/// 0x0600 ..          VERSION_LIBRARY_BASE's header
/// 0x0680 .. 0x06AE   SETPATCH_SEMAPHORE_ADDR: the `" SetPatch "` marker
///                     semaphore on SemaphoreList (see
///                     crate::execsem::install_setpatch_semaphore);
///                     its name string follows at 0x06B0
/// ..    .. 0x06CC   unused headroom
/// 0x06CC .. 0x0C00   dos.library's registered LVOs live here (T10/T11
///                     handlers register LVOs as negative as -1356 off
///                     DOS_LIBRARY_BASE; 0x0C00 - 1356 = 0x06CC)
/// 0x0C00             DOS_LIBRARY_BASE
/// 0x0C00 .. 0x0CD4   dos.library's header, `dl_TimeReq` and its timer
///                     request, and headroom
/// 0x0CD4 .. 0x0E60   utility.library's LVOs (the whole table, down to
///                     -396 = 0x0CD4)
/// 0x0E60             UTILITY_LIBRARY_BASE
/// 0x0E60 .. 0x0E82   utility.library's `struct Library` header
/// 0x0E82 .. 0x0EE0   headroom, below exec.library's whole LVO table (its
///                     deepest, `NewAddTask`, is -1056 = 0x1300 - 1056 =
///                     0x0EE0, registered or not). utility.library's base
///                     used to be 0x1000, where exec's `TaggedOpenLibrary`
///                     (-810) and `VNewRawDoFmt` (-822) were the slots of
///                     `PackBoolTags` (-42) and `FilterTagChanges` (-54):
///                     `PackBoolTags` ran `TaggedOpenLibrary` and returned
///                     0, silently, until it was registered and
///                     `vectors_stay_clear_of_each_other_and_of_library_headers`
///                     caught it. Keep the two tables apart, registered or
///                     not, so a missing function names itself
/// 0x0EE0 .. 0x1300   exec.library's LVOs
/// 0x1300             EXEC_LIBRARY_BASE
/// 0x1300 .. 0x147A   headroom (below the real struct ExecBase's LibList)
/// 0x147A .. 0x1488   ExecBase.LibList (a real struct List -- see
///                     EXEC_BASE_LIBLIST_OFFSET's docs -- at the real
///                     NDK-documented offset 378 from EXEC_LIBRARY_BASE,
///                     since real guest code, not just this runtime's
///                     own handlers, walks it directly by that offset)
/// 0x1488 .. 0x1590   the rest of the real struct ExecBase (PortList
///                     through ex_EClockFrequency at offset 568 =
///                     0x1538, incl. VBlankFrequency/
///                     PowerSupplyFrequency at 0x1512/0x1513 and
///                     SemaphoreList at 0x1514); only the fields this
///                     runtime populates hold data, the rest read 0
/// 0x1590 .. 0x15C0   the three real libraries' ln_Name strings
///                     ("dos.library"/"exec.library"/
///                     "utility.library", pointed to by their LibList
///                     nodes -- see write_library_list_nodes). They
///                     used to sit at 0x1488, which is inside the
///                     struct ExecBase fields above
/// 0x15C0 .. 0x15EC   the chip region's MemHeader (32 bytes) and its name
///                     ("chip memory"); ExecBase.MemList links it and the
///                     other regions' headers (CHIP_MEMHEADER_ADDR)
/// 0x15EC .. 0x15F0   RESMODULES_ARRAY_ADDR: ExecBase.ResModules' (empty)
///                     array, a lone 0 terminator
/// 0x15F0 .. 0x1600   headroom
/// 0x1600 .. 0x4200   the other library, device and resource bases, each
///                     in its own `0x200` chunk (`0x400` for
///                     intuition.library, scsi.device and
///                     bsdsocket.library) from MATHTRANS_LIBRARY_BASE up
///                     to BSDSOCKET_LIBRARY_BASE, and SetFunction's stub
///                     pool (STUB_POOL_BASE); see each constant's doc for
///                     its chunk
/// 0x4204 .. 0x4404   the volamos.audio AHI driver (AHISUB_LIBRARY_BASE):
///                     its library header, vectors and the pump's stub
/// 0x4400 .. 0x4402   EXIT_STUB_ADDR (TRAP_TABLE_END - 4)
/// 0x4402 .. 0x4404   DEFAULT_TRAP_CODE_ADDR (TRAP_TABLE_END - 2):
///                     ExecBase.TaskTrapCode
/// ```
///
/// Every real (non-fake) library base and its currently-implemented
/// LVOs therefore sits inside the reserved region, with room to spare
/// before any two bases' jump tables would ever collide. Fake libraries
/// (see the "vamos escape hatch" docs on [`open_library_handler`]) are
/// carved from the guest *heap* instead, well above this region, since
/// their number and jump-table extent aren't known up front.
pub const EXEC_LIBRARY_BASE: u32 = 0x1300;

/// Fake `utility.library` base address (T17). Chosen inside the gap
/// between `dos.library`'s registered LVOs (ending at [`DOS_LIBRARY_BASE`]
/// = `0x0C00`) and `exec.library`'s lowest registered LVO (`VNewRawDoFmt`
/// at `EXEC_LIBRARY_BASE - 822 = 0x0FCA`) -- see [`EXEC_LIBRARY_BASE`]'s
/// doc for the full reserved-region memory map. `0x0E60` puts the whole
/// `utility.library` table (`0x18C` bytes, `0x0CD4`..) and its `0x22`-byte
/// header between `dos.library`'s and `exec.library`'s, whose table, registered
/// or not, ends at `0x0EE0`. It was `0x1000`, where exec's `TaggedOpenLibrary`
/// and `VNewRawDoFmt` were `utility.library`'s `PackBoolTags` and
/// `FilterTagChanges` slots.
pub const UTILITY_LIBRARY_BASE: u32 = 0x0E60;

/// The `volamos.audio` AHI driver's library base ([`crate::audio`]), in a
/// `0x200` chunk of its own, `0x4204`..`0x4404`, past [`BSDSOCKET_LIBRARY_BASE`]'s:
/// the base is `0x160` into the chunk, so its vectors, down to the private
/// pump ones at `-126`, stay inside it, and the pump's stub
/// ([`crate::audio::PUMP_STUB`], 48 bytes) sits above the 34-byte `struct
/// Library` header, below the chunk's end. (The `0x2600`..`0x2800` span the
/// map below calls free is not: graphics.library's deep vectors reach into it.)
pub const AHISUB_LIBRARY_BASE: u32 = 0x4364;

/// Real `mathtrans.library` base address (see `crate::mathlibs`'s module
/// docs). Placed in the space [`crate::backend::TRAP_TABLE_SIZE`] was
/// grown to fit, past the original region's `0x1600` end: `0x1600`..
/// `0x1800` is this library's own chunk, base near its end
/// (`0x17B0`) leaves `0x1B0` (432) bytes of negative-offset headroom --
/// far more than its deepest real LVO (`SPLog10` at `-126`) -- and `0x50`
/// (80) bytes of positive-offset room for [`write_library_node`]'s
/// `struct Library` header (34 bytes needed) before the next chunk
/// starts, with margin to spare.
pub const MATHTRANS_LIBRARY_BASE: u32 = 0x17B0;

/// Real `mathieeedoubbas.library` base address -- same chunked layout as
/// [`MATHTRANS_LIBRARY_BASE`], in the next `0x1800`..`0x1A00` chunk.
/// Deepest real LVO: `IEEEDPCeil` at `-96`.
pub const MATHIEEEDOUBBAS_LIBRARY_BASE: u32 = 0x19B0;

/// Real `mathieeedoubtrans.library` base address -- same chunked layout
/// as [`MATHTRANS_LIBRARY_BASE`], in the `0x1A00`..`0x1C00` chunk.
/// Deepest real LVO: `IEEEDPLog10` at `-138`.
pub const MATHIEEEDOUBTRANS_LIBRARY_BASE: u32 = 0x1BB0;

/// Real `timer.device` base address -- same chunked layout as
/// [`MATHTRANS_LIBRARY_BASE`], in the `0x1C00`..`0x1E00` chunk.
///
/// A *device* base, not a library one, but timer.device famously
/// doubles as a library: its time-arithmetic functions (`AddTime`/
/// `SubTime`/`CmpTime`/`ReadEClock`/`GetSysTime`, LVOs `-42`..`-66`
/// past the six standard device vectors) are called through LVOs off
/// `io_Device`, which the RKRM itself documents fetching as
/// `TimerBase = TimerIO->tr_node.io_Device`. `OpenDevice` writes this
/// base into every successfully-opened timer request's `io_Device` so
/// that idiom works for real -- found via the real `PhxAss` assembler,
/// which computes its "N lines in X sec" stats line exactly that way
/// (`jsr -48(A6)` = `SubTime` off `io_Device`) and previously jumped
/// through the placeholder sentinel `1` this field used to hold. See
/// `crate::exectask`'s timer handlers.
pub const TIMER_DEVICE_BASE: u32 = 0x1DB0;

/// Byte offset of `struct DosLibrary`'s `dl_TimeReq` field from
/// [`DOS_LIBRARY_BASE`] (real NDK `dos/dosextens.h` struct layout):
/// `LibNode` ([`LIB_STRUCT_SIZE`], 34) + `dl_Root`/`dl_GV`/`dl_Root2`
/// (4 each, 12) + `dl_Unused[12]` (12) = 58. Real `dos.library` keeps an
/// internal `timerequest` permanently open on `timer.device` here for its
/// own time-arithmetic use; libnix's `clock()` (and other guest code)
/// exploits the documented RKRM idiom `TimerBase =
/// TimerIO->tr_node.io_Device` to call straight through it (e.g. `jsr
/// -60(a6)` = `ReadEClock`, see [`TIMER_DEVICE_BASE`]'s doc for the
/// `SubTime`/`PhxAss` precedent of the same idiom) without ever calling
/// `OpenDevice`/`DoIO` itself. Found via a libnix `clock()` crash:
/// without this field populated, it read back whatever the sentinel
/// prefill left there, so the fast-path jumped through a bogus address.
pub(crate) const DOS_DL_TIMEREQ_OFFSET: u32 = 58;

/// Guest address of a small, permanently-resident fake `timerequest`
/// pointed to by `dl_TimeReq` (see [`DOS_DL_TIMEREQ_OFFSET`]) -- carved
/// from the same `0x0C00`..`0x0CD4` headroom [`UTILITY_LIBRARY_BASE`]'s
/// doc describes between `dos.library`'s base and `utility.library`'s
/// own jump table, well clear of both. Only its `io_Device` field (at
/// [`DOS_TIMEREQ_IO_DEVICE_OFFSET`]) is ever read -- real guest code
/// exploiting this idiom calls straight through `io_Device`'s own LVOs
/// rather than issuing `DoIO`/`SendIO` on this request, so the rest of a
/// real `timerequest` (`io_Command`/`tr_time`/etc.) is never populated.
pub(crate) const DOS_TIMEREQ_ADDR: u32 = DOS_LIBRARY_BASE + 0x40;

/// `io_Device`'s byte offset within a `timerequest`/`IORequest` (`struct
/// Message` is 20 bytes; see `crate::exectask`'s identical offset for
/// real `OpenDevice`-built requests).
const DOS_TIMEREQ_IO_DEVICE_OFFSET: u32 = 20;

/// Total span zeroed at [`DOS_TIMEREQ_ADDR`] -- enough to cover
/// [`DOS_TIMEREQ_IO_DEVICE_OFFSET`]'s `u32`, with a little headroom.
const DOS_TIMEREQ_SIZE: u32 = 24;

/// Real `mathffp.library` base address -- same chunked layout as
/// [`MATHTRANS_LIBRARY_BASE`], in the `0x1E00`..`0x2000` chunk. Deepest
/// real LVO: `SPCeil` at `-96` (per its `.fd` file, `##bias 30` then 12
/// entries at `-6` apart: `SPFix`/`SPFlt`/`SPCmp`/`SPTst`/`SPAbs`/
/// `SPNeg`/`SPAdd`/`SPSub`/`SPMul`/`SPDiv`/`SPFloor`/`SPCeil`, `-30`
/// through `-96`).
pub const MATHFFP_LIBRARY_BASE: u32 = 0x1FB0;

/// Real `locale.library` base address -- same chunked layout as
/// [`MATHTRANS_LIBRARY_BASE`], in the `0x2000`..`0x2200` chunk. Deepest
/// real (public) LVO: `StrnCmp` at `-180` (private slots continue
/// deeper still, but no handler is ever registered for those --
/// `crate::locale`'s LVO table only names them so unknown-call
/// diagnostics can print a real function name).
pub const LOCALE_LIBRARY_BASE: u32 = 0x21B0;

/// Real `intuition.library` base address -- same chunked layout idea as
/// [`MATHTRANS_LIBRARY_BASE`], but a *double*-size chunk
/// (`0x2200`..`0x2600`, 1024 bytes instead of the usual 512): deepest
/// real (implemented) LVO here is `EasyRequestArgs` at `-588`, deeper
/// than the standard 512-byte chunk's usual `0x1B0` (432 byte)
/// headroom can cover (the full `intuition.library` interface goes
/// much deeper still -- `crate::intuition`'s LVO table only names
/// entries up through `SysReqHandler`, see that module's own
/// provenance doc, since nothing past `EasyRequestArgs` is in this
/// runtime's implemented scope). Base sits at offset `0x260` (608)
/// into the chunk: comfortably past `-588`'s magnitude, with `0x1A0`
/// (416) bytes of positive-offset room left after it for
/// [`write_library_node`]'s `struct Library` header.
pub const INTUITION_LIBRARY_BASE: u32 = 0x2460;

/// `bsdsocket.library` base address -- a double `0x3E04`..`0x4204` chunk
/// past [`SCSI_DEVICE_BASE`]'s, base `0x3AC` into it: the deepest LVO is
/// `getnameinfo` at `-822` (see `crate::lvos::bsdsocket`'s table), which
/// a single chunk's `0x1AC` bytes of negative-offset room can't hold. Its
/// first chunk, `0x2600`..`0x2800`, did, until the resolver calls put
/// their vectors in [`INTUITION_LIBRARY_BASE`]'s header. Unlike every
/// other real-library base above, this one is **not** registered
/// unconditionally by [`Runtime::new`] -- see [`crate::bsdsocket`]'s
/// module docs ("Opt-in, not always-on") and [`Runtime::
/// enable_bsdsocket`].
pub const BSDSOCKET_LIBRARY_BASE: u32 = 0x41B0;

/// `graphics.library` base address -- same chunked layout idea as
/// [`MATHTRANS_LIBRARY_BASE`], in the `0x2800`..`0x2A00` chunk (right
/// after bsdsocket.library's first one), base at the chunk's usual
/// `+0x1B0` so its negative LVO
/// slots stay inside its *own* chunk. (The first version of this
/// constant sat at the chunk *start*, `0x2800` -- which put
/// `OpenFont`(-72)/`CloseFont`(-78)'s trap words at `0x27B8`/`0x27B2`,
/// inside `bsdsocket.library`'s positive-offset `struct Library`
/// header; `enable_bsdsocket`'s `write_library_node` then zeroed them,
/// turning every graphics call under `--net` into a silent
/// execute-through-zeros slide -- see `docs/plan.md`'s 2026-08-27
/// unregistered-LVO-trap entry for the full incident.) Deepest
/// implemented LVO: `CloseFont` at `-78` (see `crate::lvos::graphics`'s
/// table) -- well within the standard `0x1B0` (432 byte) headroom. Only
/// `OpenFont`/`CloseFont` have handlers registered (see
/// `crate::graphics`'s module docs for why this library stays otherwise
/// deliberately unimplemented -- no real rendering, no
/// `layers.library`).
pub const GRAPHICS_LIBRARY_BASE: u32 = 0x29B0;

/// Real `mathieeesingbas.library` base address -- same chunked layout
/// as [`MATHTRANS_LIBRARY_BASE`], in the `0x2A00`..`0x2C00` chunk.
/// Deepest real LVO: `IEEESPCeil` at `-96`.
pub const MATHIEEESINGBAS_LIBRARY_BASE: u32 = 0x2BB0;

/// Real `mathieeesingtrans.library` base address -- same chunked layout
/// as [`MATHTRANS_LIBRARY_BASE`], in the `0x2C00`..`0x2E00` chunk.
/// Deepest real LVO: `IEEESPLog10` at `-126`.
pub const MATHIEEESINGTRANS_LIBRARY_BASE: u32 = 0x2DB0;

/// Real `battclock.resource` base address -- same chunked layout as
/// [`MATHTRANS_LIBRARY_BASE`], in the `0x3004`..`0x3200` chunk past
/// `SetFunction`'s stub pool (`crate::execsetfunc::STUB_POOL_BASE`,
/// `0x2E00`..`0x3000`) and the 4 bytes after it. A *resource* base,
/// not a library or device one, but the same shape: guest code holds
/// what `OpenResource` returned (`BattClockBase`, which NDK
/// `proto/battclock.h` declares a `struct Library *`) and calls
/// through its negative offsets. Its deepest LVO is `WriteBattClock`
/// at `-18`, so the `0x1AC` bytes of negative-offset room here are
/// enormous headroom; the `0x50` positive bytes hold
/// [`write_library_node`]'s 34-byte header plus `crate::battclock`'s
/// own private offset longword and the resource's `ln_Name` string.
/// See [`crate::battclock`]'s module docs for the resource itself and
/// why it is the one system resource volamos can provide without
/// emulating hardware (issue #278).
pub const BATTCLOCK_RESOURCE_BASE: u32 = 0x31B0;

/// Real `expansion.library` base address -- the `0x3204`..`0x3400`
/// chunk past [`BATTCLOCK_RESOURCE_BASE`]'s. Placed lower in its chunk
/// than the library bases before it (`0x3380`, not `0x33B0`) because
/// `struct ExpansionBase` is the largest header this runtime builds:
/// 88 bytes through `eb_MountList` (see
/// [`crate::expansion::EXPANSION_BASE_SIZE`]), where the usual `0x50`
/// of positive room would not fit it. That leaves `0x17C` (380) bytes
/// of negative-offset room for a jump table whose deepest vector is
/// `AddDosNode` at `-150`.
///
/// See [`crate::expansion`]'s module docs for why a runtime with no
/// expansion bus has this library at all: it is in Kickstart on every
/// real Amiga, and its absence had the real `BindDrivers` exiting `20`
/// instead of reporting -- correctly -- that there is nothing to bind.
pub const EXPANSION_LIBRARY_BASE: u32 = 0x3380;

/// Real `icon.library` base address -- the `0x3404`..`0x3604` chunk past
/// [`EXPANSION_LIBRARY_BASE`]'s, at the usual `0x1AC` into it. Deepest
/// LVO is `ChangeToSelectedIconColor` at `-198`, well inside the `0x1AC`
/// bytes of negative-offset room; the `0x50` positive bytes hold
/// [`write_library_node`]'s header. See [`crate::icon`]'s module docs
/// for which calls are implemented and why the rest fail loudly.
pub const ICON_LIBRARY_BASE: u32 = 0x35B0;

/// Real `console.device` base address -- the `0x3604`..`0x3804` chunk
/// past [`ICON_LIBRARY_BASE`]'s, at the usual `0x1AC` into it. Only the
/// library unit (`-1`) opens, and only its two library vectors exist:
/// `CDInputHandler` at `-42` and `RawKeyConvert` at `-48`, after the six
/// standard device vectors. A device base, so its node type is
/// `NT_DEVICE`, like [`TIMER_DEVICE_BASE`]'s. See [`crate::console`]'s
/// module docs (issue #425).
pub const CONSOLE_DEVICE_BASE: u32 = 0x37B0;

/// Real `keymap.library` base address -- the `0x3804`..`0x3A04` chunk
/// past [`CONSOLE_DEVICE_BASE`]'s, at the usual `0x1AC` into it. Deepest
/// LVO is `MapANSI` at `-48`. See [`crate::keymap`]'s module docs (issue
/// #462).
pub const KEYMAP_LIBRARY_BASE: u32 = 0x39B0;

/// Real `scsi.device` base address -- a double `0x3A04`..`0x3E04` chunk
/// past [`KEYMAP_LIBRARY_BASE`]'s, base at the usual `0x1AC` into it. The
/// negative side holds the six standard device vectors (`-6..-36`); the
/// positive side the `struct Library` header, name, id string and
/// `NSCMD_DEVICEQUERY`'s `SupportedCommands` list (see
/// [`crate::scsidev`], issue #461), which needs more room than a
/// single chunk leaves above the base.
pub const SCSI_DEVICE_BASE: u32 = 0x3BB0;

/// `exec/nodes.h`'s `NT_DEVICE` -- [`TIMER_DEVICE_BASE`]'s node type
/// (a device's base is `struct Device`, a `struct Library` whose
/// `ln_Type` is `NT_DEVICE` rather than `NT_LIBRARY`).
const NT_DEVICE: u8 = 3;

/// Fake `version.library` base address. `version.library` is a small
/// real AmigaOS library some `C:` commands (the real `Version` command
/// itself, confirmed empirically -- see `docs/plan.md`'s empirical-
/// corpus notes) open purely to read its own `lib_Version`/
/// `lib_Revision` as a stand-in for "the OS release version", decoupled
/// from any individual component's own version. No LVOs are registered
/// for it (nothing seen so far calls into it, only reads its header), so
/// it only needs [`write_library_node`]'s header, not jump-table
/// headroom -- placed in the otherwise-unused gap between
/// [`ABS_EXEC_BASE_ADDR`] and `dos.library`'s lowest registered LVO
/// (`0x06CC`, see [`EXEC_LIBRARY_BASE`]'s doc), nowhere near any jump
/// table.
pub const VERSION_LIBRARY_BASE: u32 = 0x0600;

/// Guest address holding the running "system's" `ExecBase` pointer --
/// `AbsExecBase`, read by real AmigaOS startup code via `move.l 4,a6`
/// (or `move.l 4.w,a6`). [`Runtime::new`] writes [`EXEC_LIBRARY_BASE`]
/// here.
pub const ABS_EXEC_BASE_ADDR: u32 = 4;

/// `struct Node`'s `ln_Type` byte offset within `struct Library` (see
/// [`write_library_node`]) -- `struct Node` is `ln_Succ`/`ln_Pred` (4
/// bytes each) then `ln_Type`.
pub(crate) const LIB_NODE_TYPE_OFFSET: u32 = 8;
/// `lib_NegSize`'s byte offset within `struct Library`: `struct Node`
/// (14 bytes) + `lib_Flags`/`lib_pad` (1 each) = 16.
const LIB_NEGSIZE_OFFSET: u32 = 16;
/// `lib_Version`'s byte offset within `struct Library`: `struct Node`
/// (14 bytes) + `lib_Flags`/`lib_pad` (1 each) + `lib_NegSize`/
/// `lib_PosSize` (2 each) = 20.
const LIB_VERSION_OFFSET: u32 = 20;
/// `lib_Revision` immediately follows `lib_Version`.
const LIB_REVISION_OFFSET: u32 = 22;
/// `sizeof(struct Library)` (NDK `exec/libraries.h`): 14 (`Node`) + 2
/// (`lib_Flags`/`lib_pad`) + 2 + 2 (`lib_NegSize`/`lib_PosSize`) + 2 + 2
/// (`lib_Version`/`lib_Revision`) + 4 (`lib_IdString`) + 4 (`lib_Sum`) +
/// 2 (`lib_OpenCnt`) = 34.
const LIB_STRUCT_SIZE: u32 = 34;
/// `exec/nodes.h`'s `NT_LIBRARY`.
const NT_LIBRARY: u8 = 9;
/// `lib_Version`/`lib_Revision` this runtime reports for every real
/// library base, matching the documented KS/WB 3.1 (V40) compatibility
/// target -- "Kickstart 40.10" is the well-known real AmigaOS 3.1 ROM
/// version string. Applied uniformly to every real base (dos.library's
/// actual 3.1 revision may differ slightly from exec.library's on a real
/// ROM); this is "reads as 3.1-ish instead of the trap-table sentinel
/// value", not byte-exact per-library parity -- see `docs/plan.md`'s
/// Phase 4 notes for where byte-exact parity is actually pursued.
const LIBRARY_VERSION: u16 = 40;
const LIBRARY_REVISION: u16 = 10;

/// Zeroes `sizeof(struct Library)` bytes at `base` and fills in
/// `lib_Node.ln_Type` (`NT_LIBRARY`) and `lib_Version`/`lib_Revision`
/// ([`LIBRARY_VERSION`]/[`LIBRARY_REVISION`]) -- just enough of a real
/// `struct Library` header that a guest reading those fields directly
/// (rather than through a documented call this runtime intercepts, e.g.
/// the real `Version` command reading `SysBase->LibNode.lib_Version`)
/// gets a real-looking answer. Every other field (`lib_Flags`,
/// `lib_IdString`, `lib_Sum`, `lib_OpenCnt`) stays zeroed -- this runtime
/// doesn't maintain a real checksum or open count, so there's nothing
/// meaningful to put there. The `Node` link pointers (`ln_Succ`/
/// `ln_Pred`) are filled in separately, by [`write_library_list_nodes`],
/// once this base has actually been linked onto `ExecBase.LibList`.
pub(crate) fn write_library_node(mem: &mut dyn AddressSpace, base: u32) {
    for i in 0..LIB_STRUCT_SIZE {
        mem.write_u8(base.wrapping_add(i), 0);
    }
    mem.write_u8(base.wrapping_add(LIB_NODE_TYPE_OFFSET), NT_LIBRARY);
    mem.write_u16(base.wrapping_add(LIB_VERSION_OFFSET), LIBRARY_VERSION);
    mem.write_u16(base.wrapping_add(LIB_REVISION_OFFSET), LIBRARY_REVISION);
}

/// Byte offset of `ExecBase.LibList` from [`EXEC_LIBRARY_BASE`] (real
/// NDK `exec/execbase.h` struct layout -- computed field-by-field since
/// there's no way to derive it from the autodocs alone):
/// `LibNode` ([`LIB_STRUCT_SIZE`], 34) + `SoftVer`/`LowMemChkSum` (2
/// each, 4) + `ChkBase` (4) + `ColdCapture`/`CoolCapture`/`WarmCapture`
/// (4 each, 12) + `SysStkUpper`/`SysStkLower` (4 each, 8) + `MaxLocMem`
/// (4) + `DebugEntry`/`DebugData`/`AlertData`/`MaxExtMem` (4 each, 16) +
/// `ChkSum` (2) + `IntVects[16]` (`struct IntVector` is 3 pointers = 12
/// bytes each, 192) + `ThisTask` (4) + `IdleCount`/`DispCount` (4 each,
/// 8) + `Quantum`/`Elapsed`/`SysFlags` (2 each, 6) + `IDNestCnt`/
/// `TDNestCnt` (1 each, 2) + `AttnFlags`/`AttnResched` (2 each, 4) +
/// `ResModules`/`TaskTrapCode`/`TaskExceptCode`/`TaskExitCode` (4 each,
/// 16) + `TaskSigAlloc` (4) + `TaskTrapAlloc` (2) + `MemList`/
/// `ResourceList`/`DeviceList`/`IntrList` ([`crate::execlist::LIST_SIZE`],
/// 14 each, 56) = 378. Real guest code (not just this runtime's own
/// handlers) can walk `SysBase->LibList` directly at this offset, so a
/// real, walkable list belongs here rather than just a populated
/// header -- confirmed needed by hand-disassembling guest code around a
/// library-list search during the `Version` investigation (see
/// `docs/plan.md`'s empirical-corpus notes), though `Version`'s own
/// Kickstart-version report turned out to come from a simpler, more
/// direct source ([`EXEC_BASE_SOFTVER_OFFSET`]) rather than this list.
pub(crate) const EXEC_BASE_LIBLIST_OFFSET: u32 = 378;

/// Byte offset of `ExecBase.PortList` from [`EXEC_LIBRARY_BASE`]: the
/// `struct List` right after `LibList` (378 + 14 = 392, NDK
/// `exec/execbase.h`). `AddPort`/`RemPort`/`FindPort` (`crate::execlist`)
/// keep a real, walkable list of public message ports here.
pub(crate) const EXEC_BASE_PORTLIST_OFFSET: u32 = EXEC_BASE_LIBLIST_OFFSET + 14;

/// Byte offsets of `ExecBase.TaskReady` and `TaskWait`: the `struct List`s
/// after `PortList` ([`EXEC_BASE_PORTLIST_OFFSET`]), 14 bytes each. The
/// scheduler keeps the tasks on them ([`crate::taskswitch::TaskScheduler::
/// sync_exec_lists`]).
pub(crate) const EXEC_BASE_TASKREADY_OFFSET: u32 = EXEC_BASE_PORTLIST_OFFSET + 14;
pub(crate) const EXEC_BASE_TASKWAIT_OFFSET: u32 = EXEC_BASE_TASKREADY_OFFSET + 14;

/// Byte offset of `ExecBase.ResourceList` from [`EXEC_LIBRARY_BASE`]:
/// `MemList` (14) sits at `LibList - 56` = 322, so `ResourceList` is
/// 322 + 14 = 336. `OpenResource`/`AddResource`/`RemResource`
/// (`crate::execlist`) keep a real, walkable list here.
pub(crate) const EXEC_BASE_RESOURCELIST_OFFSET: u32 = 336;

/// Byte offset of `ExecBase.DeviceList`: 14 bytes (one `struct List`) past
/// [`EXEC_BASE_RESOURCELIST_OFFSET`], where the field layout above puts it.
pub(crate) const EXEC_BASE_DEVICELIST_OFFSET: u32 = EXEC_BASE_RESOURCELIST_OFFSET + 14;

/// Byte offset of `ExecBase.MemList` from [`EXEC_LIBRARY_BASE`]: the
/// `struct List` just before [`EXEC_BASE_RESOURCELIST_OFFSET`]
/// (336 - 14). Holds one `MemHeader` per RAM region -- see
/// [`crate::guestmem::GuestHeap::install_memlist`] -- so a guest can
/// enumerate memory (issue #318).
pub(crate) const EXEC_BASE_MEMLIST_OFFSET: u32 = 322;

/// Byte offset of `ExecBase.MaxLocMem` from [`EXEC_LIBRARY_BASE`]:
/// `LibNode` (34) + `SoftVer`/`LowMemChkSum` (4) + `ChkBase` (4) + the
/// three capture vectors (12) + `SysStkUpper`/`SysStkLower` (8) = 62.
/// The size of chip RAM (`0x200000` on Kickstart 3.1 with 2 MiB).
pub(crate) const EXEC_BASE_MAXLOCMEM_OFFSET: u32 = 62;

/// Byte offset of `ExecBase.ResModules` from [`EXEC_LIBRARY_BASE`]:
/// `MaxLocMem` (62) + 4, `DebugEntry`/`DebugData`/`AlertData`/`MaxExtMem`
/// (16), `ChkSum` (2), `IntVects` (192), `ThisTask` (4), `IdleCount`/
/// `DispCount` (8), `Quantum`/`Elapsed`/`SysFlags` (6), `IDNestCnt`/
/// `TDNestCnt` (2) and `AttnFlags`/`AttnResched` (4) = 300.
///
/// A pointer to the array of `struct Resident` pointers the ROM found,
/// ended by a 0 (a value with bit 31 set links to another array).
/// Real programs walk it -- `C:Version` does, to look a module up by
/// name before falling back to opening it -- so it must not be NULL:
/// that made `--sanitize-lowmem` report a NULL read from a stock
/// Workbench 3.1 command. volamos keeps no ROM modules to list, so it
/// points at [`RESMODULES_ARRAY_ADDR`], an array holding only the
/// terminator.
pub(crate) const EXEC_BASE_RESMODULES_OFFSET: u32 = 300;

/// Byte offset of `ExecBase.TaskTrapCode`, the trap code a task with none
/// of its own gets: the `APTR` after `ResModules` (NDK
/// `exec/execbase.i`). Holds [`DEFAULT_TRAP_CODE_ADDR`].
pub(crate) const EXEC_BASE_TASKTRAPCODE_OFFSET: u32 = EXEC_BASE_RESMODULES_OFFSET + 4;

/// The empty `ResModules` array: one zero longword (see
/// [`EXEC_BASE_RESMODULES_OFFSET`]), in the headroom after the chip
/// `MemHeader`.
pub(crate) const RESMODULES_ARRAY_ADDR: u32 = EXEC_LIBRARY_BASE + 0x2EC;

/// Where the chip region's `MemHeader` and name live: the free headroom
/// at the end of the reserved region (see [`EXEC_LIBRARY_BASE`]'s
/// memory map), 32 bytes of header then the 12-byte name, ending before
/// [`EXIT_STUB_ADDR`]. Every other region keeps its header at its own
/// base.
pub(crate) const CHIP_MEMHEADER_ADDR: u32 = EXEC_LIBRARY_BASE + 0x2C0;

/// Byte offset of `ExecBase.SemaphoreList` from [`EXEC_LIBRARY_BASE`] --
/// same field-by-field derivation as [`EXEC_BASE_LIBLIST_OFFSET`],
/// continuing past it: `LibList` (14) + `PortList`/`TaskReady`/
/// `TaskWait` (14 each, 42) + `SoftInts[5]` (`struct SoftIntList` is a
/// `struct List` plus one `UWORD` pad, 16 bytes each, 80) +
/// `LastAlert[4]` (4 each, 16) + `VBlankFrequency`/
/// `PowerSupplyFrequency` (1 each, 2) = 378 + 14 + 42 + 80 + 16 + 2 =
/// 532. `crate::execsem`'s `FindSemaphore`/`AddSemaphore`/
/// `RemSemaphore`/`ObtainSemaphoreList`/`ReleaseSemaphoreList` need a
/// real, walkable public semaphore list here, same reasoning as
/// `LibList` above.
pub(crate) const EXEC_BASE_SEMAPHORELIST_OFFSET: u32 = 532;

/// Byte offset of `ExecBase.VBlankFrequency` (`UBYTE`) from
/// [`EXEC_LIBRARY_BASE`]; `PowerSupplyFrequency` follows at +1. See
/// [`EXEC_BASE_SEMAPHORELIST_OFFSET`]'s derivation: `SemaphoreList` is
/// 532, and these two bytes sit immediately before it. NDK 3.2
/// `exec/execbase.h` order: `LastAlert[4]`, `VBlankFrequency`,
/// `PowerSupplyFrequency`, `SemaphoreList`.
pub(crate) const EXEC_BASE_VBLANKFREQUENCY_OFFSET: u32 = 530;

/// Byte offset of `ExecBase.ex_EClockFrequency` (`ULONG`) from
/// [`EXEC_LIBRARY_BASE`]. Continuing past `SemaphoreList` (532, 14
/// bytes): `KickMemPtr`/`KickTagPtr`/`KickCheckSum` (4 each, 12) = 558,
/// `ex_Pad0` (`UWORD`, 2) = 560, `ex_LaunchPoint` (4) = 564,
/// `ex_RamLibPrivate` (4) = 568. Cross-checked against the SAS/C
/// 6.58 `exec/execbase.h` (V36 additions), which documents the field as
/// "typically 715909 for NTSC, or 709379 for PAL".
pub(crate) const EXEC_BASE_ECLOCKFREQUENCY_OFFSET: u32 = 568;

/// Where the three real libraries' `ln_Name` strings live, in the
/// headroom past the struct ExecBase fields -- see the "Reserved-region
/// memory map" doc on [`EXEC_LIBRARY_BASE`].
const EXEC_BASE_LIBRARY_NAMES_ADDR: u32 = EXEC_LIBRARY_BASE + 0x290;

/// Byte offset of `ExecBase.SoftVer` from [`EXEC_LIBRARY_BASE`]: right
/// after `LibNode` ([`LIB_STRUCT_SIZE`], 34). Documented in NDK
/// `exec/execbase.h` as "kickstart release number (obs.)" -- a single
/// legacy `UWORD`, not a version/revision pair. Confirmed empirically
/// (2026-08-18, see `docs/plan.md`'s empirical-corpus notes) that the
/// real `Version` command reads `lib_Version` for the first number of
/// its "Kickstart X.Y" report but *this* field, not `lib_Revision`, for
/// the second -- an real-world quirk worth remembering if any other
/// corpus binary reports an unexpected "revision"-looking number.
const EXEC_BASE_SOFTVER_OFFSET: u32 = 34;

/// Byte offset of `ExecBase.AttnFlags` from [`EXEC_LIBRARY_BASE`]: a
/// `UWORD` at `LibNode` (34) + `SoftVer`/`LowMemChkSum` (4) +
/// `ChkBase` (4) + `ColdCapture`/`CoolCapture`/`WarmCapture` (12) +
/// `SysStkUpper`/`SysStkLower` (8) + `MaxLocMem` (4) + `DebugEntry`/
/// `DebugData`/`AlertData`/`MaxExtMem` (16) + `ChkSum` (2) +
/// `IntVects[16]` (192) + `ThisTask` (4) + `IdleCount`/`DispCount` (8) +
/// `Quantum`/`Elapsed`/`SysFlags` (6) + `IDNestCnt`/`TDNestCnt` (2) =
/// 296 -- same field-by-field derivation as
/// [`EXEC_BASE_LIBLIST_OFFSET`]'s doc, just stopping four fields
/// earlier (`AttnFlags` immediately precedes `AttnResched`). Real
/// guest code reads this directly to detect the installed CPU/FPU
/// (`AFF_68010`/`AFF_68020`/.../`AFF_68881`/`AFF_FPU40`/`AFF_68060`,
/// `exec/execbase.h`) -- there's no library call for it, `AttnFlags`
/// itself *is* the documented interface. Found missing while running
/// the real `CPU` command (Workbench 3.1.4 `C:`), which reports
/// "System: <model> <fpu> ..." based on it.
const EXEC_BASE_ATTNFLAGS_OFFSET: u32 = 296;

/// Byte offset of `ExecBase.TaskTrapAlloc` (`UWORD`) from
/// [`EXEC_LIBRARY_BASE`]: `MemList` ([`EXEC_BASE_MEMLIST_OFFSET`], 322)
/// less 2. The traps a new task starts with
/// ([`exectask::TRAP_SYSTEM_RESERVED`]).
const EXEC_BASE_TASKTRAPALLOC_OFFSET: u32 = EXEC_BASE_MEMLIST_OFFSET - 2;

/// Byte offset of `ExecBase.SysFlags` from [`EXEC_LIBRARY_BASE`]: a
/// `UWORD` at `LibNode` (34) + `SoftVer`/`LowMemChkSum` (4) +
/// `ChkBase` (4) + `ColdCapture`/`CoolCapture`/`WarmCapture` (12) +
/// `SysStkUpper`/`SysStkLower` (8) + `MaxLocMem` (4) + `DebugEntry`/
/// `DebugData`/`AlertData`/`MaxExtMem` (16) + `ChkSum` (2) +
/// `IntVects[16]` (192) + `ThisTask` (4) + `IdleCount`/`DispCount` (8) +
/// `Quantum`/`Elapsed` (4) = 292 -- same field-by-field derivation as
/// [`EXEC_BASE_ATTNFLAGS_OFFSET`]'s doc, stopping two fields earlier
/// (`SysFlags` immediately follows `Elapsed`, immediately precedes
/// `IDNestCnt`). Not modeled at all before issue #121: the only
/// consumer is [`permit_handler`](crate::exectask::permit_handler)'s
/// new `SFB_SAR` check (real `sched_yield()`'s mechanism --
/// `Forbid(); SysBase->SysFlags |= 1<<15; Permit();` -- needs a real
/// guest-readable/writable field to set that bit in and clear it from).
pub(crate) const EXEC_BASE_SYSFLAGS_OFFSET: u32 = 292;

/// `ExecBase.ThisTask` -- `<exec/execbase.h>`: `LibNode` (34) +
/// `SoftVer` (2) + `LowMemChkSum` (2) + `ChkBase` (4) +
/// `ColdCapture`/`CoolCapture`/`WarmCapture` (12) + `SysStkUpper`/
/// `SysStkLower` (8) + `MaxLocMem` (4) + `DebugEntry`/`DebugData`/
/// `AlertData`/`MaxExtMem` (16) + `ChkSum` (2) + `IntVects[16]` (192) =
/// 276 -- same field-by-field derivation as
/// [`EXEC_BASE_ATTNFLAGS_OFFSET`]'s doc, just stopping right before it
/// (`ThisTask` immediately precedes `IdleCount`). Real guest code reads
/// this directly (an inline `struct Task*` field read, not a library
/// call -- `FindTask(NULL)` is the documented equivalent, but plenty of
/// real startup code, e.g. libnix's Workbench-vs-CLI detection, reads
/// the field inline instead) to find its own current task/process.
/// Found missing while running the real `AmiSnap` binary (Simon's own
/// project, `~/src/amisnap`, linked with libnix): with this never
/// written, guest code reading `ExecBase->ThisTask` got `0`, then added
/// `pr_MsgPort`'s offset (92, see
/// [`crate::exectask::PR_MSGPORT_OFFSET`]) to get a bogus port address
/// (`0x5c`) for its startup-time `WaitPort` call.
pub(crate) const EXEC_BASE_THISTASK_OFFSET: u32 = 276;

/// Byte offset of `ExecBase.DispCount` (`ULONG`, "dispatch count") from
/// [`EXEC_LIBRARY_BASE`]: after `ThisTask` (276) and `IdleCount` (280).
/// exec adds one each time its dispatcher loads a task, and `ixemul`'s
/// `force_task_switch()` spins on it until it changes (issue #615).
pub(crate) const EXEC_BASE_DISPCOUNT_OFFSET: u32 = 284;

/// Byte offsets of `ExecBase.IDNestCnt` and `TDNestCnt` (`BYTE`s) from
/// [`EXEC_LIBRARY_BASE`], after `SysFlags` (292).
pub(crate) const EXEC_BASE_IDNESTCNT_OFFSET: u32 = 294;
pub(crate) const EXEC_BASE_TDNESTCNT_OFFSET: u32 = 295;

/// Writes the running task's `Disable()` and `Forbid()` nesting into
/// `ExecBase.IDNestCnt`/`TDNestCnt` as exec keeps it: -1 outside them, the
/// depth minus one inside. `ixemul`'s `setrun()` reads them to decide
/// whether it may force a task switch (issue #615); the scheduler holds the
/// real counts.
pub(crate) fn sync_nest_counts(mem: &mut dyn AddressSpace, tasks: &mut TaskScheduler) {
    // Only when they changed: this runs after every library call.
    let Some((forbid, disable)) = tasks.nest_counts_if_changed() else {
        return;
    };
    mem.write_u8(
        EXEC_LIBRARY_BASE + EXEC_BASE_IDNESTCNT_OFFSET,
        disable as u8,
    );
    mem.write_u8(EXEC_LIBRARY_BASE + EXEC_BASE_TDNESTCNT_OFFSET, forbid as u8);
}

/// Counts a dispatch in `ExecBase.DispCount`.
fn count_dispatch(mem: &mut dyn AddressSpace) {
    let at = EXEC_LIBRARY_BASE + EXEC_BASE_DISPCOUNT_OFFSET;
    let count = mem.read_u32(at);
    mem.write_u32(at, count.wrapping_add(1));
}

/// Guest address of the `u32` cell holding the current `CACRF_*` cache-
/// control bits -- see [`EXEC_LIBRARY_BASE`]'s "Reserved-region memory
/// map" doc.
pub const CACHE_BITS_ADDR: u32 = 0x0500;

/// [`CACHE_BITS_ADDR`]'s value at `Runtime::new` time: every
/// documented "enable"/"burst" bit set (`CACRF_EnableI`/`IBE`/
/// `EnableD`/`DBE`/`EnableE`/`CopyBack`/`WriteAllocate`), no
/// freeze/clear bits -- a plausible "everything cached" boot default
/// (real Kickstart enables the caches it has by default), not a
/// bit-exact match for any one real machine's actual boot-time CACR
/// value (this runtime doesn't model per-model cache availability, so
/// e.g. a `--cpu 68000` run still reports 68030-only bits like
/// `EnableD` as set -- harmless, since a well-behaved caller only
/// checks bits its own `AttnFlags`-detected CPU actually has).
pub(crate) const CACHE_BITS_DEFAULT: u32 = 0xC000_3111;

/// Guest address of the trampoline primitive's continuation stub -- see
/// [`ContinuationStack`]'s docs and [`EXEC_LIBRARY_BASE`]'s "Reserved-
/// region memory map" doc. Sits in the headroom immediately after
/// [`CACHE_BITS_ADDR`]'s cell, well clear of `dos.library`'s registered
/// LVOs starting at `0x06CC`.
pub const CONTINUATION_STUB_ADDR: u32 = 0x0504;

/// The time slice an equal-or-higher-priority ready task waits for the
/// running one to finish before taking the CPU (issue #461, see
/// [`Runtime::quantum_end`]): real exec's `ExecBase.Quantum` ("# of
/// ticks per time slice", `<exec/execbase.h>`) defaults to 4 ticks of
/// the 50 Hz VBlank, 80 ms (AROS `rom/exec/prepareexecbase.c` sets the
/// same 4). Checked once per [`crate::backend`] check batch, so the
/// slice can run a little long, never short.
pub(crate) const QUANTUM: std::time::Duration = std::time::Duration::from_millis(80);

/// How often a run with more than one task looks at the host break flag
/// while the guest runs without trapping (see [`Runtime::quantum_end`]'s
/// neighbour in the run loop): the folding itself happens at traps, as
/// always, and this only covers a task spinning while the main task
/// waits for the break.
const HOST_BREAK_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// How often a task that has a `tc_Launch` has it called while it runs
/// without being switched out (issue #615). On a real machine something else
/// of the system's wakes often enough that a running task is interrupted and
/// resumed -- which is what calls its `tc_Launch`, and for `ixemul` delivers
/// its pending signals -- about ten times a second even if it is the only
/// task of the program's own: 19 calls in 2 s measured on Kickstart 3.1 on
/// an A4000, one every 105 ms. This runtime has no such background tasks, so
/// without this a signal that became pending while the task ran would be
/// delivered at its next ordinary switch, which for a task that never waits
/// may be never. It is called at the first library call after this long,
/// not at an arbitrary instruction (see `Runtime::relaunch_at_call`).
const LAUNCH_TICK: std::time::Duration = std::time::Duration::from_millis(100);

/// Guest address of the task-exit stub (issue #121) -- see
/// [`crate::taskswitch`]'s module doc and [`crate::exectask::
/// create_task`]'s doc. Sits in the same unused headroom immediately
/// after [`CONTINUATION_STUB_ADDR`], well clear of `dos.library`'s
/// registered LVOs starting at `0x06CC`. Every `CreateNewProc` child
/// task's initial stack has this pushed as its return address, so a
/// child that falls off the end of its `NP_Entry` without calling
/// anything terminal itself traps here instead of resuming into
/// whatever garbage happens to sit below its stack. An `AddTask` task
/// whose `finalPC` is NULL gets it too (issue #461): there it is exec's
/// "general finalizer", `RemTask(NULL)`, and the handler tells the two
/// kinds of task apart.
pub const TASK_EXIT_STUB_ADDR: u32 = 0x0506;

/// Guest address of the stub a `tc_Launch` hook returns to (issue #615):
/// the two return addresses [`crate::execlaunch::enter_tc_launch`] puts on
/// its stack, like the `jsr`s of exec's dispatcher. In the same headroom,
/// after [`TASK_EXIT_STUB_ADDR`].
pub const LAUNCH_RETURN_STUB_ADDR: u32 = 0x0508;

/// Guest address of `ex_LaunchPoint` (issue #615), exec's routine that
/// restores a task's context from the frame `A5` points at: what
/// ExecBase +560 holds, and `A4` when `tc_Launch` is entered.
pub const LAUNCH_POINT_STUB_ADDR: u32 = 0x050A;

// None of the runtime's own cells may sit in the exception vector table: a
// real `68040.library`/`68060.library` writes handler pointers into vectors
// 48-55 (`0xC0..0xE0`), which once overwrote the continuation stub and the
// cache-bits cell (#409). The whole table is the guest's, all 256 vectors
// (issue #414).
const _: () = {
    assert!(TRAP_TABLE_BASE == 256 * 4);
    assert!(CACHE_BITS_ADDR >= TRAP_TABLE_BASE);
    assert!(CONTINUATION_STUB_ADDR >= TRAP_TABLE_BASE);
    assert!(TASK_EXIT_STUB_ADDR >= TRAP_TABLE_BASE);
    assert!(LAUNCH_RETURN_STUB_ADDR >= TRAP_TABLE_BASE);
    assert!(LAUNCH_POINT_STUB_ADDR >= TRAP_TABLE_BASE);
    assert!(LAUNCH_POINT_STUB_ADDR + 2 <= VERSION_LIBRARY_BASE);
    assert!(DOS_LIBRARY_BASE >= TRAP_TABLE_BASE);
    assert!(VERSION_LIBRARY_BASE >= TRAP_TABLE_BASE);
    // The highest base, plus the room its header and tables need, must
    // end before the exit stub that closes the region.
    assert!(SCSI_DEVICE_BASE + 0x200 <= EXIT_STUB_ADDR);
};

/// Guest address of the trap entry stubs: one `ILLEGAL` (`0x4AFC`) word
/// per exception vector, the one for vector `n` at `TRAP_ENTRY_STUBS_ADDR
/// + 2 * n`, whose address [`install_trap_vectors`] puts in vector `n`'s
/// slot. Vectors 0 and 1 have no stub: they hold no handler (vector 1 is
/// `AbsExecBase`).
///
/// # Why: exec's trap handling
///
/// Real exec points the CPU exception vectors at one trap handler of its
/// own, which hands the exception to the running task's `tc_TrapCode`:
/// "At entry to the task's trap handler, the system stack contains a
/// processor-dependent trap frame as defined in the 68000/10/20/30
/// manuals. A longword exception number is added to this frame. ... To
/// return from trap processing, remove the exception number from the
/// stack ... and then perform a return from exception (RTE)" (RKRM
/// Libraries, "Exec Tasks", Trap Handlers). A task whose `tc_TrapCode`
/// is NULL gets `ExecBase.TaskTrapCode`, whose default "generally
/// displays a Software Error Requester or Alert" (same chapter). AROS's
/// m68k exec does the same: `M68KExceptionInit` points vectors 2-63 (2-47
/// on a 68000) except 24-31 at one helper, and `M68KExceptionAction`
/// takes `tc_TrapCode`, falling back to `SysBase->TaskTrapCode`
/// (`arch/m68k-all/kernel/m68k_exception.c`); `AddTask` fills in a NULL
/// `tc_TrapCode` from `TaskTrapCode` (`rom/exec/newaddtask.c`).
///
/// Here the stubs stand in for that helper. A stub's `ILLEGAL` surfaces
/// as a trap the run loop intercepts by its address, before anything
/// else: it pushes the vector number, as the RKRM describes, and resumes
/// at the task's trap code. Doing it host-side rather than in guest code
/// leaves every register untouched and needs one word per vector, which
/// is what tells the vectors apart on a 68000, whose frames carry no
/// vector number. The trap code returns with `ADDQ.L #4,SP; RTE`, or
/// passes the exception on to the handler it replaced by jumping to it
/// with the number still on the stack.
///
/// Before this, the slots were zero. A program with no handler of its
/// own, which on AmigaOS gets the alert, ran off through address 0 here
/// into the runtime's stubs and stopped with a report about those
/// (issue #167); a program that handled its exceptions through
/// `tc_TrapCode`, as the RKRM shows, never saw them.
///
/// # What goes through them
///
/// The exceptions the `m68k` crate takes itself jump straight through the
/// slot: integer divide by zero, `CHK`, `TRAPV`, address and bus errors,
/// the FPU's arithmetic exceptions (vectors 48-54) when the FPCR enables
/// them, and on a 68040 or 68060 what the chip leaves to its support
/// package (11, 55, 60, 61; overflow and underflow, 51 and 53, even when
/// disabled, #556) unless `--fpsp` executes it. The ones it surfaces to
/// the host instead -- `ILLEGAL` and undecodable opcodes, `TRAP #n`,
/// `BKPT`, Line-F, and the FPU-absence trap before the 68040 -- reach the
/// same slot through `Cpu::take_hardware_exception`. A-line opcodes are
/// library calls and never go through vector 10; its stub is there for a
/// program that jumps through the slot itself.
///
/// The interrupt autovectors 24-31 get no stub: exec's interrupt code
/// owns them, not the task, and nothing here raises an interrupt.
///
/// A program that writes its own handler into a slot replaces the stub
/// for that vector, as it would replace exec's.
pub const TRAP_ENTRY_STUBS_ADDR: u32 = TRAP_TABLE_BASE;

/// One past the last trap entry stub: vectors 0-63, 2 bytes each.
const TRAP_ENTRY_STUBS_END: u32 = TRAP_ENTRY_STUBS_ADDR + 64 * 2;

/// What [`Runtime::trap_code_report`] makes of an exception that reached
/// the default trap code.
struct TrapReport {
    /// The stop's report.
    reason: String,
    /// The instruction that raised the exception, or the next one where
    /// the frame has only that (the report says so).
    pc: u32,
    /// How many bytes the exception number and frame take on the stack.
    stacked: u32,
    /// The SR the instruction ran with, from the frame.
    sr: u16,
}

/// Whether vector `vec_num` has a trap entry stub: 2-63 but the
/// interrupt autovectors 24-31.
fn has_trap_entry_stub(vec_num: u32) -> bool {
    (2..64).contains(&vec_num) && !(24..=31).contains(&vec_num)
}

/// The vector whose trap entry stub is at `pc`, if it is one.
fn trap_entry_vector(pc: u32) -> Option<u32> {
    (TRAP_ENTRY_STUBS_ADDR..TRAP_ENTRY_STUBS_END)
        .contains(&pc)
        .then(|| (pc - TRAP_ENTRY_STUBS_ADDR) / 2)
        .filter(|&vec_num| pc & 1 == 0 && has_trap_entry_stub(vec_num))
}

/// The size in bytes of a 68010-or-later exception frame of `format`, as
/// the `m68k` crate's frame builders stack it, or `None` for one it does
/// not stack.
fn exception_frame_size(format: u16) -> Option<u32> {
    match format {
        0x0 | 0x1 => Some(8),
        0x2 | 0x3 => Some(12),
        0x4 => Some(16),
        0x7 => Some(60),
        0x8 => Some(58),
        0x9 => Some(20),
        0xA => Some(32),
        0xB => Some(92),
        _ => None,
    }
}

/// Guest address of exec's default trap code, `ExecBase.TaskTrapCode`,
/// which every task's `tc_TrapCode` starts as: a single `ILLEGAL`
/// (`0x4AFC`) word. Where real exec puts up an alert, reaching it stops
/// the run with a report naming the exception, read from the exception
/// number and frame on the stack (`Runtime::trap_code_report`). A
/// program's trap code that passes an exception it does not handle on to
/// the handler it replaced ends up here too, as on AmigaOS.
///
/// Placed in the space [`crate::backend::TRAP_TABLE_SIZE`] was grown to
/// fit (4 bytes -- this opcode word plus one padding word, so
/// [`crate::backend::TRAP_TABLE_END`] stays 4-byte aligned -- at the very
/// end of the reserved region, immediately after [`EXIT_STUB_ADDR`]'s
/// own 4-byte slot) -- see `TRAP_TABLE_SIZE`'s doc for the full growth
/// history. Before the trap entry stubs, the word was the "Line-F
/// decline stub", put straight into the FPU exception vectors' slots for
/// the same purpose (#167, #217, #556, #560).
pub const DEFAULT_TRAP_CODE_ADDR: u32 = TRAP_TABLE_END - 2;

/// `ILLEGAL` (m68k opcode `0x4AFC`) -- the simplest opcode that surfaces
/// cleanly through the existing `StepResult::IllegalInstruction`/
/// `CycleBatchExit::IllegalInstruction` path with no new plumbing.
const ILLEGAL_OPCODE: u16 = 0x4AFC;

/// Writes the trap entry stubs and the default trap code, points
/// vectors 2-63 except 24-31 at the stubs, and sets
/// `ExecBase.TaskTrapCode` -- see [`TRAP_ENTRY_STUBS_ADDR`]. Called from
/// [`Runtime::new`] after its sentinel prefill, which covers the stubs'
/// addresses.
fn install_trap_vectors<M: AddressSpace>(mem: &mut M) {
    for vec_num in (2..64).filter(|&vec_num| has_trap_entry_stub(vec_num)) {
        let stub = TRAP_ENTRY_STUBS_ADDR + 2 * vec_num;
        mem.write_u16(stub, ILLEGAL_OPCODE);
        mem.write_u32(vec_num * 4, stub);
    }
    mem.write_u16(DEFAULT_TRAP_CODE_ADDR, ILLEGAL_OPCODE);
    mem.write_u32(
        EXEC_LIBRARY_BASE + EXEC_BASE_TASKTRAPCODE_OFFSET,
        DEFAULT_TRAP_CODE_ADDR,
    );
}

/// Byte length of each library's `ln_Name` string, including its `NUL`
/// terminator, as laid out by [`write_library_list_nodes`] in the
/// headroom above `ExecBase.LibList` -- see the "Reserved-region memory
/// map" doc on [`EXEC_LIBRARY_BASE`].
const LIBRARY_NAME_AREA_SIZE: u32 = 16;

/// Builds a real, walkable `ExecBase.LibList` (see
/// [`EXEC_BASE_LIBLIST_OFFSET`]'s docs for why a real list, not just
/// populated headers, is needed) linking the three real library bases
/// ([`DOS_LIBRARY_BASE`]/[`EXEC_LIBRARY_BASE`]/[`UTILITY_LIBRARY_BASE`])
/// on by name, using [`crate::execlist`]'s own `List`/`Node` primitives
/// and offset constants (the exact same linked-list shape `AddTail`/
/// `FindName` handlers work with, so nothing about this list is special-
/// cased). Each base's embedded `struct Node` (the first 14 bytes of the
/// `struct Library` [`write_library_node`] already wrote) becomes a real
/// list node: `ln_Name` is pointed at a `NUL`-terminated name string
/// written into the headroom just above the list itself, at
/// `EXEC_LIBRARY_BASE + EXEC_BASE_LIBLIST_OFFSET + LIST_SIZE + n *
/// LIBRARY_NAME_AREA_SIZE`.
fn write_library_list_nodes(mem: &mut dyn AddressSpace) {
    let list_addr = EXEC_LIBRARY_BASE + EXEC_BASE_LIBLIST_OFFSET;
    crate::execlist::init_list_header(mem, list_addr);

    let names_start = EXEC_BASE_LIBRARY_NAMES_ADDR;
    let libraries: [(u32, &str); 3] = [
        (DOS_LIBRARY_BASE, "dos.library"),
        (EXEC_LIBRARY_BASE, "exec.library"),
        (UTILITY_LIBRARY_BASE, "utility.library"),
    ];
    for (i, (base, name)) in libraries.into_iter().enumerate() {
        let name_addr = names_start + (i as u32) * LIBRARY_NAME_AREA_SIZE;
        crate::guestmem::write_c_string(mem, name_addr, name.as_bytes());
        mem.write_u32(base + crate::execlist::LN_NAME, name_addr);
        crate::execlist::add_tail_impl(mem, list_addr, base);
    }
}

/// What a host-side library call handler is given to do its work: mutable
/// access to the CPU (registers), guest memory, an output sink for
/// anything the call writes to "stdout" (e.g. `PutStr`), and the guest
/// heap (for handlers that need to allocate guest-visible structures,
/// e.g. T10/T11's `FileHandle`/`FileInfoBlock`).
pub struct HandlerContext<'a, C: Cpu> {
    pub cpu: &'a mut C,
    pub mem: &'a mut C::Memory,
    pub out: &'a mut dyn Write,
    pub heap: &'a mut GuestHeap,
    /// The registry of known library bases (real and vamos-style
    /// auto-created fakes; see [`LibraryRegistry`]). `exec.library`'s
    /// `OpenLibrary`/`OldOpenLibrary` consult and grow this; the shared
    /// fake-library-vector handler reads it (via [`HandlerContext::pc`])
    /// to name which fake library a trapped call belongs to.
    pub registry: &'a mut LibraryRegistry,
    /// Guest address of the trapping A-line opcode that led to this
    /// call (i.e. the LVO address, `base + lvo`). Most handlers don't
    /// need this (they already know their own LVO), but the shared
    /// fake-library-vector handler does, since one handler instance
    /// serves every auto-created fake library's entire jump table.
    pub pc: u32,
    /// Host-side `dos.library` state (T10): the file-handle registry,
    /// current `IoErr()` value, and (optionally) a [`Vfs`] for path
    /// resolution. See [`crate::dosfile`]'s module docs.
    pub dos: &'a mut DosState,
    /// Guest address of the fake "current task" `struct Task` (Phase 3
    /// stage 5). Guest memory at this address is the sole authority for
    /// its signal state (`tc_SigAlloc`/`tc_SigWait`/`tc_SigRecvd`/
    /// `tc_SigExcept`) -- see [`crate::exectask`]'s module docs. Also
    /// used by [`crate::execlist::create_msg_port_handler`] to fill in
    /// `mp_SigTask`.
    pub current_task: u32,
    /// Guest address of the fake-jump-table A-line trap this call came
    /// through -- `base + lvo`, same value [`HandlerContext::pc`]
    /// carries for the shared fake-library-vector handler, but exposed
    /// generally here (issue #121) because a handler that blocks its
    /// own task (`Wait` with nothing satisfied) needs it as that task's
    /// resume `pc`: the live `Cpu::pc()` has already advanced past the
    /// trap into the next jump-table slot, which is meaningless to
    /// resume at, while re-trapping at this exact address is what makes
    /// "resume a blocked task" mean "re-enter the same library call
    /// from scratch" -- see [`crate::taskswitch`]'s module doc.
    pub trap_pc: u32,
    /// Cooperative task-switching state (issue #121) -- see
    /// [`crate::taskswitch`]'s module doc. `Wait`/`Signal`/`Permit`/
    /// `SetTaskPri`/`CreateNewProc` are the only handlers that touch
    /// this; everything else can ignore it exactly as before this
    /// field existed.
    pub tasks: &'a mut TaskScheduler,
    /// Slot a handler that opens a resource (`OpenLibrary`/
    /// `OldOpenLibrary`, `Open`) can fill in with a human-readable
    /// description of what it opened and the outcome -- see
    /// [`CallInfo::detail`]'s doc for the full rationale and format
    /// examples. Reset to `None` before every dispatched call; almost
    /// every handler leaves it alone.
    pub call_detail: &'a mut Option<String>,
    /// Host-side pending stack for the trampoline primitive -- see
    /// [`ContinuationStack`]'s docs. Any handler can call
    /// [`ContinuationStack::trampoline`] on this to run a guest
    /// subroutine (which may itself make ordinary library calls) and
    /// resume, host-side, once it returns -- the mechanism that lets a
    /// multi-phase operation like a disk library's `initFunction`/`Open`
    /// sequence (see the library/device-loading plan's L3) run as
    /// ordinary guest code instead of needing CPU-reentrancy machinery.
    pub continuations: &'a mut ContinuationStack<C>,
    /// Host-side `bsdsocket.library` state (the open-socket handle table
    /// and `Errno()`/`SetErrnoPtr()` bookkeeping) -- see
    /// [`crate::bsdsocket`]'s module docs. Always present (a plain,
    /// empty [`BsdSocketState`] if [`Runtime::enable_bsdsocket`] was
    /// never called) so this struct's shape doesn't change based on
    /// whether networking is enabled; only the *library* is
    /// conditionally registered, not this field.
    pub bsdsocket: &'a mut BsdSocketState,
    /// Host-side `intuition.library` state (T-screen): the always-open
    /// default (`"Workbench"`) public screen's guest address, lazily
    /// allocated on first use -- see [`crate::intuition`]'s module docs.
    pub intuition: &'a mut crate::intuition::IntuitionState,
    /// Host-side `timer.device` state (issue #237, sub-problem #2):
    /// `TR_ADDREQUEST` requests `SendIO`'d but not yet due -- see
    /// [`exectask::PendingTimers`]'s docs.
    pub timers: &'a mut exectask::PendingTimers,
    /// Every host-implemented Exec device (`timer.device`,
    /// `console.device`), which `OpenDevice` finds by name and
    /// `DoIO`/`SendIO`/`WaitIO`/`AbortIO` by `io_Device` -- see
    /// [`crate::execio`]'s module docs. Fixed once [`Runtime::new`] has
    /// built it.
    pub devices: &'a crate::execio::DeviceRegistry<C>,
    /// `scsi.device`'s units, one per `-D`/`--disk` image (issue #461).
    pub disks: &'a mut crate::scsidev::ScsiDevice,
    /// Set by `ColdReboot` ([`crate::exectask`]): the run ends as a reset
    /// would end it. See [`Runtime::cold_rebooted`].
    pub cold_reboot: &'a mut bool,
}

/// A host-side implementation of one AmigaOS library call.
///
/// Implementations read arguments from `ctx.cpu`/`ctx.mem` (per the real
/// call's register-based calling convention), do their work, and write a
/// result back to `D0` (again, matching real AmigaOS convention) before
/// returning `Ok(())`. Returning `Err` aborts the run with a
/// [`RuntimeError`].
pub trait LibraryHandler<C: Cpu> {
    /// Calls the emulated library function.
    fn call(&mut self, ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError>;
}

impl<C: Cpu, F> LibraryHandler<C> for F
where
    F: FnMut(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>,
{
    fn call(&mut self, ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
        self(ctx)
    }
}

/// Wraps the handler of a `dos.library` function that takes a `FileHandle`
/// in `D1`, so that a handle a program copied field by field is the handle
/// it copies by the time the handler runs: see
/// [`crate::dosfile::DosState::resolve_copied_handle`], issue #571.
struct ResolveCopiedHandle<H>(H);

impl<C: Cpu, H: LibraryHandler<C>> LibraryHandler<C> for ResolveCopiedHandle<H> {
    fn call(&mut self, ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
        crate::dosfile::resolve_file_handle_arg(ctx);
        self.0.call(ctx)
    }
}

/// One registered library-call slot: enough metadata to log it (for
/// `--verbose`) plus the handler itself.
struct Slot<C: Cpu> {
    library: String,
    lvo: i32,
    handler_name: String,
    handler: Box<dyn LibraryHandler<C>>,
}

/// Details of a dispatched (or attempted) library call, used both for
/// `--verbose` logging and for error reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallInfo {
    pub library: String,
    pub lvo: i32,
    pub handler_name: String,
    /// A human-readable description of what a *resource-opening* call
    /// actually opened -- the requested name and outcome, e.g.
    /// `"library \"version.library\" -> base 0x0200 (real)"` or
    /// `"file \"SYS:s/startup-sequence\" (MODE_OLDFILE) -> FAILED
    /// (ERROR_OBJECT_NOT_FOUND)"`. Only the handlers for calls that open
    /// something (`OpenLibrary`/`OldOpenLibrary`, `Open`) fill this in
    /// (via [`HandlerContext::call_detail`]); every other call leaves it
    /// `None`. This is what `--snoop` (see `crates/volamos/src/main.rs`)
    /// filters down to -- a `SnoopDos`-style resource-open log, distinct
    /// from `--verbose`'s "every trapped call" firehose, added because
    /// diagnosing exactly this kind of thing (which library/file a real
    /// corpus binary was actually opening) by hand-adding and removing
    /// temporary `eprintln!`s in individual handlers turned out to be a
    /// recurring need during the empirical-corpus work (see
    /// `docs/plan.md`'s Phase 3 notes).
    pub detail: Option<String>,
}

impl fmt::Display for CallInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}({:+}) -> {}",
            self.library, self.lvo, self.handler_name
        )?;
        if let Some(detail) = &self.detail {
            write!(f, " [{detail}]")?;
        }
        Ok(())
    }
}

/// Errors a [`LibraryHandler`] can report, or that dispatch itself can hit
/// before ever reaching a handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// The trapping A-line opcode's slot has no registered handler (a
    /// `jsr`/`jmp` landed somewhere inside the jump-table region that
    /// [`LibraryTable::register`] never wrote an entry for).
    UnknownCall {
        /// Address of the trapping instruction.
        pc: u32,
        /// The full trapping opcode word.
        opcode: u16,
        /// Best-effort guess at which library base this call was relative
        /// to, and the LVO offset from it, computed against every base
        /// that has at least one registered slot.
        candidates: Vec<(String, i32)>,
    },
    /// A handler reported its own failure (e.g. malformed guest input).
    HandlerFailed {
        library: String,
        lvo: i32,
        handler_name: String,
        message: String,
    },
    /// [`LibraryTable::register_by_name`] was asked to register a function
    /// name that isn't in the supplied [`LvoEntry`] table.
    UnknownLibraryFunction { library: String, name: String },
    /// The current task's stack pointer (`A7`) is outside its
    /// `tc_SPLower`/`tc_SPUpper` bounds (read fresh from guest memory --
    /// see `Runtime::check_stack`, which is
    /// `StackSwap`-aware). This is the "stack-overflow bug class vamos
    /// is known to hit" (`docs/plan.md`'s Phase 3 scope): a guest
    /// program that recurses or allocates a large stack frame runs off
    /// the end of its (fake, host-allocated) stack region and starts
    /// corrupting whatever guest memory happens to sit past it, which
    /// otherwise fails confusingly far from the real cause. Checked once
    /// per dispatched trap (the same granularity as host-break polling,
    /// [`crate::exectask::fold_pending_host_break`]) -- see
    /// [`Runtime::run`]'s doc for the granularity caveat.
    ///
    /// That granularity has a second-order consequence this error's
    /// `Display` distinguishes: a guest that overflows and keeps running
    /// *without making any library call* (e.g. a panic handler that
    /// re-panics forever while formatting its own message) can push `A7`
    /// down through the entire guest heap -- task struct included --
    /// before the next trap gives this check a chance to fire. By then
    /// `tc_SPLower`/`tc_SPUpper` are whatever stack debris landed on
    /// them, recognizable when they read back inverted (`lower >
    /// upper`), a state no code path in this runtime ever writes. The
    /// overflow itself is still real; only the bounds are garbage.
    ///
    /// `private` says the bounds are those of a stack the program gave
    /// itself in a block of its own (see [`Runtime::check_stack`]) and has
    /// run off the end of, not the task's: `--stack` would not help.
    StackOverflow {
        a7: u32,
        lower: u32,
        upper: u32,
        private: bool,
    },
    /// The guest reached [`CONTINUATION_STUB_ADDR`] with nothing on
    /// [`ContinuationStack`]'s pending list to run -- see
    /// [`continuation_stub_handler`]. Always a bug (either this
    /// runtime's own trampoline bookkeeping is out of sync, or a guest
    /// program somehow jumped straight to the internal stub address
    /// without going through [`ContinuationStack::trampoline`]), never a
    /// legitimate guest program state -- reported loudly rather than
    /// treated as a silently-swallowed `rts`.
    EmptyContinuationStack { pc: u32 },
    /// A `CreateNewProc` child task ran off the end of its `NP_Entry`
    /// (reached the task-exit stub, issue #121) and no other task is
    /// runnable to switch to -- an orphaned deadlock, not the ordinary
    /// "a blocked `Wait`/`Signal` can't be satisfied" case (that's
    /// [`DispatchError::HandlerFailed`], since it's a real library call
    /// genuinely failing); reported the same way
    /// [`DispatchError::EmptyContinuationStack`] is, since this is also
    /// a fixed-stub condition rather than a library call.
    TaskDeadlock,
}

/// The smallest block [`Runtime::check_stack`] will take a program's stack
/// to be in.
const PRIVATE_STACK_MIN: u32 = 512;

impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DispatchError::UnknownCall {
                pc,
                opcode,
                candidates,
            } => match candidates.as_slice() {
                [(name, offset)] if name.contains('/') => write!(
                    f,
                    "unhandled library call: {name} ({offset:+}) is not implemented \
                         (opcode {opcode:#06x} at {pc:#010x})"
                ),
                [] => write!(
                    f,
                    "unhandled library call: opcode {opcode:#06x} at {pc:#010x} \
                         (no known library base nearby)"
                ),
                _ => {
                    write!(
                        f,
                        "unhandled library call: opcode {opcode:#06x} at {pc:#010x} \
                             (candidates: "
                    )?;
                    for (i, (lib, offset)) in candidates.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{lib} ({offset:+})")?;
                    }
                    write!(f, ")")
                }
            },
            DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                message,
            } => write!(f, "{library}({lvo:+}) [{handler_name}] failed: {message}"),
            DispatchError::UnknownLibraryFunction { library, name } => {
                write!(f, "{library}: no LVO metadata for function {name:?}")
            }
            DispatchError::StackOverflow {
                a7,
                lower,
                upper,
                private: true,
            } => write!(
                f,
                "stack overflow: A7 {a7:#010x} is outside the stack the program switched to, \
                 the block [{lower:#010x}, {upper:#010x}] it allocated for it -- the stack \
                 has run past the end of its own block (--stack sizes the task's own stack, \
                 not this one)"
            ),
            DispatchError::StackOverflow {
                a7, lower, upper, ..
            } => {
                if lower > upper {
                    // Inverted bounds can't have come from this runtime
                    // (Runtime::new's layout arithmetic always yields
                    // lower <= upper, and stack_swap_handler copies a
                    // caller-supplied StackSwapStruct verbatim): they
                    // mean tc_SPLower/tc_SPUpper themselves were
                    // overwritten with garbage. Seen in the wild with a
                    // guest whose panic handler re-panicked forever: the
                    // recursion ran A7 down through the entire guest
                    // heap without a single intervening library call
                    // (the only point this check runs -- see
                    // `Runtime::check_stack`'s granularity caveat), trampled
                    // the task struct, and the next trap then read stack
                    // debris back as "bounds". Suggesting --stack for
                    // that case sends the user chasing a knob that can't
                    // help, so name the real situation instead.
                    write!(
                        f,
                        "stack overflow: A7 {a7:#010x} is outside the current task's stack \
                         bounds, and the bounds themselves read back inverted \
                         (tc_SPLower {lower:#010x} > tc_SPUpper {upper:#010x}) -- the task \
                         struct has been overwritten, which usually means the stack already \
                         ran far past its region (e.g. runaway recursion) and corrupted the \
                         guest heap before this call; a larger --stack will not help"
                    )
                } else {
                    write!(
                        f,
                        "stack overflow: A7 {a7:#010x} is outside the current task's stack bounds \
                         [{lower:#010x}, {upper:#010x}] -- try running with a larger --stack"
                    )
                }
            }
            DispatchError::EmptyContinuationStack { pc } => write!(
                f,
                "continuation stub trapped at {pc:#010x} with no pending continuation \
                 (guest jumped to the trampoline stub directly, or ContinuationStack \
                 bookkeeping is out of sync)"
            ),
            DispatchError::TaskDeadlock => write!(
                f,
                "a CreateNewProc child task exited and no other task is runnable: \
                 every remaining task is blocked on a signal nothing will ever set"
            ),
        }
    }
}

impl std::error::Error for DispatchError {}

/// A registry of fake library jump-table entries and the handlers they
/// dispatch to. See the module docs for the full trap flow.
pub struct LibraryTable<C: Cpu> {
    slots: HashMap<u16, Slot<C>>,
    /// Next slot number [`LibraryTable::register`] will hand out. Starts
    /// at 1 since slot 0 is reserved for [`UNKNOWN_SLOT`].
    next_slot: u16,
    /// Every distinct `(library name, base address)` a slot has been
    /// registered against, used to produce helpful diagnostics for
    /// unhandled calls.
    bases: HashMap<String, u32>,
    /// LVO metadata table associated with each library base that's been
    /// registered through [`LibraryTable::register_by_name`] (bare
    /// [`LibraryTable::register`] calls don't populate this -- they have
    /// no table to record). Used to resolve unknown-call diagnostics for
    /// that base down to a function name instead of a raw offset.
    tables: HashMap<u32, &'static [LvoEntry]>,
    /// The size of each base's jump table: the magnitude of the deepest
    /// LVO registered on it. [`LibraryTable::write_jump_table_size`]
    /// stores it as the base's `lib_NegSize`.
    jump_table_sizes: HashMap<u32, u16>,
    /// How many times each slot's handler has been dispatched, keyed by
    /// slot number so the per-call cost is one integer hashmap bump (the
    /// `library`/`handler_name` strings are resolved from [`Self::slots`]
    /// only at report time -- see [`LibraryTable::call_counts`]). Counted
    /// unconditionally (the dispatch path already clones two `String`s
    /// per call for [`CallInfo`], so this is noise), consumed only by
    /// `--clock-mhz`'s exit report (issue #109): native handlers run in
    /// zero emulated cycles, so without these counts a benchmark has no
    /// way to see how much of its work bypassed the cycle count.
    dispatch_counts: HashMap<u16, u64>,
    /// Total bytes the `CopyMem`/`CopyMemQuick` pair has been asked to
    /// copy (`D0` at call entry, accumulated in [`LibraryTable::dispatch`]
    /// before the handler runs) -- the motivating case for issue #109:
    /// a guest `memcpy` routed through exec's `CopyMem` does its copying
    /// natively, in zero emulated cycles, and this is the direct measure
    /// of how much copying was invisible that way.
    copy_mem_bytes: u64,
}

impl<C: Cpu> Default for LibraryTable<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Cpu> LibraryTable<C> {
    /// Creates an empty table (no jump-table entries registered yet).
    pub fn new() -> Self {
        Self {
            slots: HashMap::new(),
            next_slot: UNKNOWN_SLOT + 1,
            dispatch_counts: HashMap::new(),
            copy_mem_bytes: 0,
            bases: HashMap::new(),
            tables: HashMap::new(),
            jump_table_sizes: HashMap::new(),
        }
    }

    /// Registers a handler for `library`'s LVO `lvo` at `base`, writing
    /// the trapping A-line opcode into `mem` at `base + lvo`. Returns the
    /// slot index assigned (mostly useful for tests).
    ///
    /// # Panics
    ///
    /// Panics if more than [`MAX_LIBRARY_SLOTS`] `- 2` handlers have
    /// already been registered (slot 0 is reserved for "unknown call" and
    /// the top slot is reserved for the exit sentinel).
    pub fn register(
        &mut self,
        mem: &mut C::Memory,
        base: u32,
        lvo: i32,
        library: &str,
        handler_name: &str,
        handler: impl LibraryHandler<C> + 'static,
    ) -> u16 {
        let slot = self.next_slot;
        // < LAUNCH_POINT_SLOT, not just < FAKE_LIB_SLOT: UAELIB_SLOT,
        // CONTINUATION_SLOT, TASK_EXIT_SLOT and the two tc_Launch stubs all
        // sit below FAKE_LIB_SLOT
        // (MAX_LIBRARY_SLOTS - 2) and are bound via register_fixed_slot,
        // not through this counter -- an unbounded run of ordinary
        // registrations must stop short of all of them, or next_slot could
        // eventually collide with and silently overwrite their entries.
        assert!(
            slot < LAUNCH_POINT_SLOT,
            "LibraryTable: too many registered handlers (max {})",
            LAUNCH_POINT_SLOT - 1
        );
        self.next_slot += 1;

        let addr = base.wrapping_add(lvo as u32);
        let opcode = 0xA000 | slot;
        mem.write_u16(addr, opcode);

        let size = self.jump_table_sizes.entry(base).or_default();
        *size = (*size).max(lvo.unsigned_abs() as u16);
        self.bases.insert(library.to_string(), base);
        let handler: Box<dyn LibraryHandler<C>> =
            if library == "dos.library" && crate::dosfile::takes_file_handle_in_d1(handler_name) {
                Box::new(ResolveCopiedHandle(handler))
            } else {
                Box::new(handler)
            };
        self.slots.insert(
            slot,
            Slot {
                library: library.to_string(),
                lvo,
                handler_name: handler_name.to_string(),
                handler,
            },
        );
        slot
    }

    /// Convenience wrapper around [`LibraryTable::register`] that looks up
    /// `name`'s LVO in `table` (an [`LvoEntry`] table, e.g.
    /// [`crate::lvos::dos::DOS_LVOS`]) instead of requiring the caller to
    /// know the raw offset. Also records `table` against `base` so
    /// [`DispatchError::UnknownCall`] can resolve *other*, unregistered
    /// LVOs on this same base down to a function name (see
    /// [`LibraryTable::dispatch`]).
    ///
    /// Returns [`DispatchError::UnknownLibraryFunction`] if `name` isn't in
    /// `table`, rather than panicking -- `table` may be incomplete (a
    /// handwritten table for a library `tools/gen_lvos.py` hasn't been run
    /// against yet) and callers should be able to handle that as an
    /// ordinary error, e.g. surfacing "unimplemented library function" at
    /// startup instead of aborting.
    pub fn register_by_name(
        &mut self,
        mem: &mut C::Memory,
        base: u32,
        table: &'static [LvoEntry],
        library: &str,
        name: &str,
        handler: impl LibraryHandler<C> + 'static,
    ) -> Result<u16, DispatchError> {
        let entry =
            find_by_name(table, name).ok_or_else(|| DispatchError::UnknownLibraryFunction {
                library: library.to_string(),
                name: name.to_string(),
            })?;
        let lvo = entry.lvo;
        let entry_name = entry.name;
        self.tables.insert(base, table);
        Ok(self.register(mem, base, lvo, library, entry_name, handler))
    }

    /// Stores the size of the jump table registered at `base` as its
    /// `lib_NegSize`, as `MakeLibrary` does. Programs read it to tell
    /// whether a library has a call before making it, e.g. libnix's
    /// libsocket for the bsdsocket.library calls that AmiTCP 3 lacks.
    pub(crate) fn write_jump_table_size(&self, mem: &mut C::Memory, base: u32) {
        let size = self.jump_table_sizes.get(&base).copied().unwrap_or(0);
        mem.write_u16(base.wrapping_add(LIB_NEGSIZE_OFFSET), size);
    }

    /// [`Self::write_jump_table_size`] for every base with a handler.
    fn write_jump_table_sizes(&self, mem: &mut C::Memory) {
        for &base in self.jump_table_sizes.keys() {
            self.write_jump_table_size(mem, base);
        }
    }

    /// Binds `slot` directly to `handler` without writing any jump-table
    /// opcode word or consuming a `next_slot` counter value (unlike
    /// [`LibraryTable::register`]). Used exactly once, at
    /// [`Runtime::new`] time, to bind [`FAKE_LIB_SLOT`] to the shared
    /// [`fake_lib_vector_handler`]: every word [`open_library_handler`]
    /// later writes into a fake library's jump-table block reuses this
    /// same slot number, so one handler instance serves every
    /// auto-created fake library, keyed at call time by [`HandlerContext::pc`]
    /// rather than by slot.
    fn register_fixed_slot(&mut self, slot: u16, handler: impl LibraryHandler<C> + 'static) {
        self.register_fixed_slot_named(slot, "<fake>", "<fake-library-vector>", handler);
    }

    /// [`Self::register_fixed_slot`] with explicit `--verbose`/report names.
    fn register_fixed_slot_named(
        &mut self,
        slot: u16,
        library: &str,
        handler_name: &str,
        handler: impl LibraryHandler<C> + 'static,
    ) {
        self.slots.insert(
            slot,
            Slot {
                library: library.to_string(),
                lvo: 0,
                handler_name: handler_name.to_string(),
                handler: Box::new(handler),
            },
        );
    }

    /// Dispatches a trapped A-line `opcode` encountered at `pc`. On
    /// success, returns the [`CallInfo`] describing what was called (for
    /// `--verbose` logging).
    ///
    /// `ctx.pc` must already be set to the trapping opcode's address
    /// (this is also where `ctx.cpu`/`ctx.mem`/etc. get handed to
    /// whichever handler is dispatched to, per [`HandlerContext`]'s
    /// docs).
    /// Every dispatched call so far, as `("library/handler", count)`
    /// pairs sorted by descending count (ties broken by name, so the
    /// order is deterministic). Slot numbers are resolved to names here,
    /// at report time, rather than on the per-call hot path -- see
    /// [`Self::dispatch_counts`]'s field doc. Consumed by `--clock-mhz`'s
    /// exit report (issue #109).
    pub fn call_counts(&self) -> Vec<(String, u64)> {
        let mut counts: Vec<(String, u64)> = self
            .dispatch_counts
            .iter()
            .map(|(slot, &count)| {
                let name = self
                    .slots
                    .get(slot)
                    .map(|entry| format!("{}/{}", entry.library, entry.handler_name))
                    .unwrap_or_else(|| format!("slot {slot}"));
                (name, count)
            })
            .collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts
    }

    /// Total bytes `CopyMem`/`CopyMemQuick` have been asked to copy --
    /// see [`Self::copy_mem_bytes`]'s field doc.
    pub fn copy_mem_bytes(&self) -> u64 {
        self.copy_mem_bytes
    }

    /// Which library calls an unregistered slot at `pc` could be. `pc` is
    /// an address in the jump-table region, so it is a call into library
    /// `base` only if `pc - base` is one of that library's LVOs. Every
    /// base is tried, and a base whose table names the function at that
    /// offset is a real match; the rest are arithmetic that happens to
    /// give a number (the same `pc` is some small offset from every other
    /// base). When any base names the call, only those are returned, so
    /// the diagnostic names the function the guest called. Otherwise (no
    /// table, or no LVO there) every base is listed with its raw offset.
    fn unknown_call_candidates(&self, pc: u32) -> Vec<(String, i32)> {
        let all: Vec<(String, i32, bool)> = self
            .bases
            .iter()
            .map(|(lib, &base)| {
                let offset = pc as i64 as i32 - base as i32;
                match self
                    .tables
                    .get(&base)
                    .and_then(|table| find_by_lvo(table, offset))
                {
                    Some(found) => (format!("{lib}/{}", found.name), offset, true),
                    None => (lib.clone(), offset, false),
                }
            })
            .collect();
        let named = all.iter().any(|(_, _, named)| *named);
        all.into_iter()
            .filter(|(_, _, is_named)| *is_named || !named)
            .map(|(label, offset, _)| (label, offset))
            .collect()
    }

    fn dispatch(
        &mut self,
        opcode: u16,
        ctx: &mut HandlerContext<'_, C>,
    ) -> Result<CallInfo, DispatchError> {
        let pc = ctx.pc;
        let slot = opcode & 0x0FFF;
        let Some(entry) = self.slots.get_mut(&slot) else {
            let candidates = self.unknown_call_candidates(pc);
            return Err(DispatchError::UnknownCall {
                pc,
                opcode,
                candidates,
            });
        };

        let mut info = CallInfo {
            library: entry.library.clone(),
            lvo: entry.lvo,
            handler_name: entry.handler_name.clone(),
            detail: None,
        };

        // Dispatch accounting for `--clock-mhz`'s exit report (issue
        // #109): native handlers run in zero emulated cycles, so these
        // counts are the only way a cycle-counted run can see how much
        // of its work bypassed the cycle count. The CopyMem pair's `D0`
        // (size in bytes) is read here, *before* the handler runs, so
        // it's the caller's own value regardless of what the handler
        // does to the registers.
        *self.dispatch_counts.entry(slot).or_insert(0) += 1;
        if entry.handler_name == "CopyMem" || entry.handler_name == "CopyMemQuick" {
            self.copy_mem_bytes += u64::from(ctx.cpu.data_register(DataRegister(0)));
        }

        // Handlers construct their own `DispatchError::HandlerFailed`
        // with accurate `library`/`lvo`/`handler_name` fields (see e.g.
        // `putstr_handler`), so unlike an earlier version of this code,
        // nothing here rewrites those fields from the slot's registered
        // metadata: the shared fake-library-vector handler (see
        // `fake_lib_vector_handler`) reports a *different* library/LVO
        // per call (resolved from `pc` against the fake library that
        // owns this slot's opcode), which a blanket rewrite from the
        // slot's own (generic, shared) metadata would clobber.
        entry.handler.call(ctx)?;
        info.detail = ctx.call_detail.take();

        Ok(info)
    }
}

/// Whether a [`LibraryRegistry`] entry is backed by a real emulated jump
/// table, or was auto-created by [`open_library_handler`]'s vamos-style
/// escape hatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryKind {
    /// A library base this runtime actually emulates (has real,
    /// individually-registered LVO handlers), e.g. `dos.library`.
    Real,
    /// A library base auto-created because `OpenLibrary`/
    /// `OldOpenLibrary` was asked for a name this runtime doesn't
    /// implement. `OpenLibrary` itself never fails for these -- only
    /// calling one of the fake library's vectors does, with a
    /// diagnostic naming the library (see [`fake_lib_vector_handler`]).
    /// Shaped so a future real-library-backed base (Phase 3's `LoadSeg`
    /// passthrough for e.g. the math libraries) can slot in as a third
    /// kind without disturbing this one.
    Faked,
    /// A library base backed by a genuinely `LoadSeg`ed, `InitResident`ed
    /// disk library (`library-device-loading-plan.md`'s L3) -- real
    /// relocated 68k code, with a real jump table built by
    /// [`crate::execlib::make_library`]. A repeat `OpenLibrary` of the
    /// same name must run the real protocol again (version check, then
    /// the library's own `Open` vector) rather than just handing back the
    /// cached base -- see [`crate::execlib::reopen`].
    Loaded,
}

/// The host-side record [`LibraryRegistry::register_loaded`] keeps for a
/// [`LibraryKind::Loaded`] library -- everything a later `CloseLibrary`
/// (L4) will need to unwind a load (`seglist_bptr`/`alloc_addr`), plus the
/// `base` already available via [`LibraryRegistry::lookup`] (duplicated
/// here too since it's cheaper to carry than to look up twice, and this
/// record is the natural place a future L4 `CloseLibrary` handler will
/// index from).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadedLibrary {
    /// The library base address (same value [`LibraryRegistry::lookup`]
    /// returns for this name).
    pub base: u32,
    /// The `BPTR` [`crate::dosfile::DosState::load_seg`] returned for this
    /// library's seglist -- what a future `CloseLibrary`'s delayed-expunge
    /// path would pass to `UnLoadSeg`.
    pub seglist_bptr: u32,
    /// The address and size of the [`GuestHeap`] allocation
    /// [`crate::execlib::make_library`] made for the base -- what a
    /// `CloseLibrary` expunge passes to [`GuestHeap::free`], see
    /// [`Self::base_allocation`]. `None` for a library that built its own
    /// base (a non-`RTF_AUTOINIT` init calling `MakeLibrary`/`AllocMem`
    /// itself, or any `AddLibrary` call): the base's memory is then the
    /// library's own to free (its Expunge code does a `FreeMem`, as on
    /// real exec), so the host never frees it.
    pub alloc: Option<(u32, u32)>,
}

impl LoadedLibrary {
    /// The address of the base's allocation, for the host to free, if it
    /// is still live with the size [`crate::execlib::make_library`] gave
    /// it. `None` once the library's Expunge has freed it (as a
    /// conventional Expunge does, libnix4.library's among them), or once
    /// a block of another size has been allocated there.
    pub fn base_allocation(&self, heap: &GuestHeap) -> Option<u32> {
        self.alloc
            .filter(|&(addr, size)| heap.size_of_live_alloc(addr) == Some(size))
            .map(|(addr, _)| addr)
    }
}

/// One auto-created fake library's jump-table block, recorded so
/// [`fake_lib_vector_handler`] can resolve a trapped call's `pc` back to
/// a library name + offset (see [`LibraryRegistry::resolve_fake`]).
#[derive(Debug, Clone)]
struct FakeLibrary {
    name: String,
    /// The fake library's base address (the value returned in `D0`);
    /// the jump-table block occupies `[base - size, base)`.
    base: u32,
    size: u32,
}

/// Registry of known library bases by name -- both the runtime's real,
/// individually-emulated libraries ([`LibraryKind::Real`], registered
/// once at [`Runtime::new`] time) and any fake libraries
/// [`open_library_handler`] auto-creates on demand ([`LibraryKind::
/// Faked`]). `exec.library`'s `OpenLibrary`/`OldOpenLibrary` consult
/// this to avoid creating duplicate fake bases for repeat `OpenLibrary`
/// calls of the same unimplemented name.
///
/// Deliberately a separate type from [`LibraryTable`] (rather than a
/// field on it): [`LibraryTable::dispatch`] already holds a mutable
/// borrow of one registered handler slot while calling it, and
/// `OpenLibrary`'s handler needs to *insert* a new library base while
/// running as one of those very slots -- keeping this registry as an
/// independent value on [`Runtime`] (passed into [`HandlerContext`]
/// alongside, not through, the table) sidesteps that aliasing
/// conflict entirely.
#[derive(Debug, Clone, Default)]
pub struct LibraryRegistry {
    known: HashMap<String, (u32, LibraryKind)>,
    fakes: Vec<FakeLibrary>,
    /// [`LibraryKind::Loaded`] libraries' extra bookkeeping, keyed by the
    /// same name as `known` -- see [`LoadedLibrary`]'s doc.
    loaded: HashMap<String, LoadedLibrary>,
    /// Per-opener bases that have not been closed, with the name of their
    /// library: the bases a [`LibraryKind::Loaded`] library's Open
    /// returned other than its own, as libnix4.library's does.
    opener_bases: HashMap<u32, String>,
    /// The `--cpu-library` open name ([`Runtime::prepare_cpu_library`]):
    /// if it fails to load, `OpenLibrary` returns `NULL` rather than a
    /// stand-in, so the run stops instead of going on without handlers.
    cpu_library: Option<String>,
    /// The libraries being loaded from disk whose init routine has not
    /// returned (issue #552), each with the task that is loading it: the
    /// key is the one [`Self::lookup`] finds a loaded library under.
    loading: HashMap<String, u32>,
}

impl LibraryRegistry {
    /// Records that `task` has started loading the library `key`, whose init
    /// routine is now running (and may block).
    pub fn begin_loading(&mut self, key: &str, task: u32) {
        self.loading.insert(key.to_string(), task);
    }

    /// Records that the load of `key` is over, loaded or not.
    pub fn finish_loading(&mut self, key: &str) {
        self.loading.remove(key);
    }

    /// The task that is in the middle of loading `key`, if there is one.
    pub fn loading_task(&self, key: &str) -> Option<u32> {
        self.loading.get(key).copied()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Records a real, emulated library base (e.g. `dos.library` ->
    /// [`DOS_LIBRARY_BASE`]).
    pub fn register_real(&mut self, name: &str, base: u32) {
        self.known
            .insert(name.to_string(), (base, LibraryKind::Real));
    }

    /// Whether `name` is the `--cpu-library` file, which must load for real.
    fn is_cpu_library(&self, name: &str) -> bool {
        self.cpu_library.as_deref() == Some(name)
    }

    /// Looks up a previously-registered (real or fake) library base by
    /// name.
    pub fn lookup(&self, name: &str) -> Option<(u32, LibraryKind)> {
        self.known.get(name).copied()
    }

    /// Records a newly auto-created fake library base and its
    /// jump-table block size, so future `OpenLibrary` calls for the
    /// same name reuse it, and [`Self::resolve_fake`] can name it.
    fn register_fake(&mut self, name: &str, base: u32, size: u32) {
        self.known
            .insert(name.to_string(), (base, LibraryKind::Faked));
        self.fakes.push(FakeLibrary {
            name: name.to_string(),
            base,
            size,
        });
    }

    /// Records a newly `LoadSeg`ed-and-`InitResident`ed library base
    /// ([`crate::execlib`]'s L3 open state machine, on a successful
    /// `initFunc`) -- both in `known` (so [`Self::lookup`] returns
    /// [`LibraryKind::Loaded`] for `name` from here on) and in `loaded`
    /// (so a future `CloseLibrary`/`reopen` can find the seglist/alloc
    /// bookkeeping [`LoadedLibrary`] carries). `alloc` is the address and
    /// size of the host's allocation for the base, if it made one.
    pub fn register_loaded(
        &mut self,
        name: &str,
        base: u32,
        seglist_bptr: u32,
        alloc: Option<(u32, u32)>,
    ) {
        self.known
            .insert(name.to_string(), (base, LibraryKind::Loaded));
        self.loaded.insert(
            name.to_string(),
            LoadedLibrary {
                base,
                seglist_bptr,
                alloc,
            },
        );
    }

    /// Looks up a [`LibraryKind::Loaded`] library's [`LoadedLibrary`]
    /// bookkeeping by name -- `None` for anything not registered via
    /// [`Self::register_loaded`] (including `Real`/`Faked` entries).
    pub fn loaded_library(&self, name: &str) -> Option<&LoadedLibrary> {
        self.loaded.get(name)
    }

    /// Reverse lookup of a [`LibraryKind::Loaded`] library's name by its
    /// base address (`library-device-loading-plan.md` §2.4, L4):
    /// `CloseLibrary`'s only argument is a base (`A1`), not a name, so
    /// [`crate::dispatch::close_library_handler`] needs this to decide
    /// whether a given base belongs to a genuinely loaded library at all
    /// (as opposed to a [`LibraryKind::Real`]/[`LibraryKind::Faked`] base,
    /// which stays a no-op) before handing off to
    /// [`crate::execlib::begin_close`]. A plain linear scan over `loaded`
    /// -- kept minimal per the plan's brief, since this map holds at most
    /// a handful of entries (the libraries a given run has actually
    /// disk-loaded), not a hot path worth indexing by base.
    pub fn loaded_library_by_base(&self, base: u32) -> Option<&str> {
        self.loaded
            .iter()
            .find(|(_, l)| l.base == base)
            .map(|(name, _)| name.as_str())
    }

    /// Removes a [`LibraryKind::Loaded`] library's registry entries
    /// entirely -- `known` (so a later `OpenLibrary` of the same name
    /// finds nothing and triggers a completely fresh disk load, rather
    /// than resolving to a stale cached base), `loaded` (its bookkeeping
    /// is meaningless once the library is expunged), and its per-opener
    /// bases that were not closed (a later close of one is ignored). Called
    /// from [`crate::execlib`]'s `CloseLibrary` delayed-expunge path
    /// (`library-device-loading-plan.md` §2.4) once the library's own
    /// Close vector has signalled (by returning a non-`NULL` segList) that
    /// this was the last close.
    pub fn unregister_loaded(&mut self, name: &str) {
        self.known.remove(name);
        self.loaded.remove(name);
        self.opener_bases.retain(|_, library| library != name);
    }

    /// Records `base`, which the Open of the loaded library `name`
    /// returned, if it is a per-opener base.
    pub fn record_open(&mut self, name: &str, base: u32) {
        if base != 0 && self.loaded.get(name).is_some_and(|l| l.base != base) {
            self.opener_bases.insert(base, name.to_string());
        }
    }

    /// The name of the loaded library that a `CloseLibrary` of `base`
    /// closes: the library's own base, or a per-opener base its Open
    /// returned. A per-opener base is forgotten, since it is being closed.
    pub fn close_base(&mut self, base: u32) -> Option<String> {
        if let Some(name) = self.loaded_library_by_base(base) {
            return Some(name.to_string());
        }
        self.opener_bases.remove(&base)
    }

    /// Given the guest address a trapped call landed at, finds the fake
    /// library (if any) whose jump-table block contains it, returning
    /// its name and the LVO offset (`pc - base`, always `<= 0`) within
    /// it.
    fn resolve_fake(&self, pc: u32) -> Option<(&str, i32)> {
        self.fakes
            .iter()
            .find(|f| pc >= f.base.wrapping_sub(f.size) && pc < f.base)
            .map(|f| (f.name.as_str(), pc as i64 as i32 - f.base as i32))
    }
}

/// One pending host continuation, boxed so [`ContinuationStack`] can hold
/// a heterogeneous stack of them. `FnOnce` (not `FnMut`/`Fn`) is
/// deliberate: [`ContinuationStack::trampoline`] arranges for a
/// continuation to run exactly once -- when its paired guest
/// subroutine's `rts` traps back to [`CONTINUATION_STUB_ADDR`] -- and
/// popping the `Box` out of the pending stack to call it already
/// consumes it; there's no scenario where it needs to run again.
type Continuation<C> = Box<dyn FnOnce(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>>;

/// One pending entry: the continuation itself, plus whether
/// [`Runtime::run`]'s generic post-dispatch epilogue must be skipped once
/// it finishes. `true` for anything pushed via [`ContinuationStack::
/// trampoline_now`] (the caller already set `pc`/`sp` to the exact
/// correct resume state itself, with nothing meaningful left on the
/// guest stack for a "pop into `pc`" to find); `false` for
/// [`ContinuationStack::trampoline`] (the whole point there *is* the
/// generic epilogue's pop, to unwind back to whatever pushed
/// `subroutine_entry`, or to a further chained trampoline).
type PendingEntry<C> = (bool, u32, Continuation<C>);

/// The trampoline primitive (library/device-loading plan §2.1, phase
/// "L2"): lets a [`LibraryHandler`] run an arbitrary guest subroutine --
/// one that may itself make ordinary library calls, which is the whole
/// point, see below -- and get control back, host-side, once that
/// subroutine returns.
///
/// # Why this exists
///
/// [`Runtime::run`]'s dispatch loop performs the `rts` for every
/// dispatched handler *itself*, in host code (module docs, "Jump-table
/// mechanics" step 4): after a handler returns, the loop pops whatever
/// is on top of the guest stack into `PC`. That means a handler that
/// pushes a chosen address onto the guest stack before returning
/// controls where execution resumes next -- and if that address is the
/// entry point of a real guest subroutine, the *ordinary* main loop runs
/// it natively, dispatching any library calls it makes exactly like any
/// other guest code. No new stepping/reentrancy machinery is needed for
/// that part; it falls out of the loop's existing behavior for free.
///
/// This is the fix for a real, already-documented limitation:
/// `execfmt.rs`'s `RawDoFmt` `PutChProc` callout and `Supervisor`
/// handler used to step the CPU themselves, in a private loop, to call
/// back into guest code synchronously -- and both explicitly did *not*
/// support the stepped routine making further library calls, because a
/// nested `Cpu::step` loop has no way to route a trap through
/// [`LibraryTable::dispatch`] without reentering [`Runtime::run`] itself.
/// The trampoline sidesteps the problem entirely by not stepping at all:
/// it lets the *existing* dispatch loop do the work, split across two
/// (or more) handler invocations instead of one. `call_put_ch_proc`'s
/// private loop was replaced by a chain of trampolined calls, one per
/// output character (issue #192). `supervisor_handler`, the other one,
/// no longer needs a continuation at all: it enters its routine through
/// an exception frame that returns straight to the caller.
///
/// # Mechanism
///
/// [`ContinuationStack::trampoline`], called from inside a handler:
///
/// 1. Pushes [`CONTINUATION_STUB_ADDR`] onto the guest stack.
/// 2. Pushes `subroutine_entry` onto the guest stack, on top of that.
/// 3. Pushes `continuation` onto this (host-side) stack.
///
/// The handler then simply returns `Ok(())`. [`Runtime::run`]'s generic
/// post-dispatch `rts` pops `subroutine_entry` into `PC`, and the guest
/// subroutine runs natively through the ordinary main loop. Its own
/// final `rts` pops `CONTINUATION_STUB_ADDR` into `PC`, which traps
/// ([`continuation_stub_handler`], bound to [`CONTINUATION_SLOT`] via
/// `register_fixed_slot` exactly like [`FAKE_LIB_SLOT`]/[`EXIT_SLOT`]):
/// the stub pops the most recently pushed continuation off this stack
/// and runs it with the live `HandlerContext`, free to read the
/// subroutine's `D0`, push another trampoline for a further phase, or
/// set final result registers. After the continuation returns, the
/// *same* generic post-dispatch `rts` fires again and pops whatever is
/// now on top of the guest stack -- either the original caller's return
/// address (untouched beneath everything, if this was the final phase)
/// or a fresh entry address the continuation itself just pushed (if it
/// chained another trampoline). One stub address and one slot therefore
/// serve arbitrarily many phases and arbitrary nesting; the phases
/// themselves live entirely host-side, as closures on this stack.
///
/// # Register discipline is the caller's job
///
/// This primitive only manipulates the guest stack and this host-side
/// pending list. It never touches `D0`/`D1`/`A0`/`A1`/`A6`/etc. -- the
/// handler calling [`ContinuationStack::trampoline`] is responsible for
/// setting whatever input registers the trampolined subroutine expects,
/// either before or after the `trampoline` call (both work equally well,
/// since `trampoline` doesn't read or write any register itself). Per
/// the plan's §2.1 register-preservation note, the only register this
/// runtime is ever on the hook to *restore* across a trampolined call is
/// `A6` (the ABI makes `D0`/`D1`/`A0`/`A1` scratch, and a well-behaved
/// callee preserves `D2`-`D7`/`A2`-`A5` itself) -- and doing that is a
/// specific state machine's business (e.g. an L3 `OpenLibrary`
/// continuation saving and restoring its caller's `A6` around the Open
/// vector call), not something this generic primitive tracks for every
/// use.
///
/// # Why not on [`LibraryRegistry`]
///
/// The plan's §2.1 sketch initially suggested this pending state could
/// live on [`LibraryRegistry`] alongside the fake-library bookkeeping.
/// It can't: a continuation closure is generic over `C: Cpu` (it takes a
/// `&mut HandlerContext<'_, C>`), but `LibraryRegistry` is deliberately
/// *not* generic (its own doc comment explains why: it's held
/// independently of `LibraryTable<C>` on `Runtime<C>` to sidestep a
/// mutable-borrow aliasing conflict) and derives `Clone`/`Debug`, neither
/// of which a boxed `dyn FnOnce` can support. So this pending list lives
/// in its own small type instead, held as its own field on `Runtime<C>`
/// (alongside `registry`, not inside it) and threaded into
/// [`HandlerContext`] as a new field, the same way `call_detail` already
/// is. This is a mechanical necessity forced by the closure's generic
/// type, not a reconsideration of the plan's design.
///
/// # Failure hygiene
///
/// No unwind or cleanup machinery backs this stack. A [`DispatchError`]/
/// [`RuntimeError`] raised while a continuation is pending (by the
/// trampolined subroutine, by the continuation itself, or by anything
/// else in the run) is already fatal to the whole [`Runtime::run`] call
/// -- the run stops and the error propagates out, discarding this
/// `Runtime` (and its half-unwound pending stack) entirely. There is
/// deliberately nothing here that tries to run "cleanup" continuations
/// on the error path; per the plan's §5.5, that would only matter for a
/// scenario (recovering a *live* `Runtime` after a failed trampoline and
/// continuing to run it) this codebase has never needed. Symmetrically,
/// if the guest program reaches [`EXIT_STUB_ADDR`] while continuations
/// are still pending here (a guest that exits mid-trampoline, bypassing
/// the stub entirely), [`Runtime::run`] just returns the exit code as
/// usual -- the run is over either way, so an unpopped continuation or
/// two is inert, not a leak worth detecting.
pub struct ContinuationStack<C: Cpu> {
    pending: Vec<PendingEntry<C>>,
    /// Set by [`continuation_stub_handler`] when the continuation it
    /// just ran was pushed via [`Self::trampoline_now`] -- see
    /// [`PendingEntry`]'s doc. [`Runtime::run`]'s generic post-dispatch
    /// epilogue checks and clears this (via [`Self::take_skip_epilogue`])
    /// immediately after every dispatch, right alongside its existing
    /// [`crate::taskswitch::TaskScheduler::has_pending_switch`] check --
    /// both are "don't run the generic pop-into-`pc` this time" signals,
    /// just for different reasons (a switch not yet applied, vs. one a
    /// continuation already fully applied itself).
    skip_epilogue: bool,
    /// The task whose guest stack a continuation pushed *now* would be
    /// returned to from: set by [`Runtime::run`] before every dispatch
    /// and by the task-switch hooks' own trampolines. Each pending entry
    /// remembers it, and [`continuation_stub_handler`] only pops an entry
    /// owned by the task that hit the stub. One global LIFO let a task
    /// switch inside a trampolined routine (a `RunCommand` child that
    /// `Wait`s, a disk-library init, ...) hand another task's closure to
    /// the wrong task (issue #359).
    owner: u32,
    /// How many trampolines have ever been pushed: [`Runtime::run`]
    /// compares it across a dispatch to tell whether the handler already
    /// arranged to run guest code, in which case it must not start
    /// pending software interrupts too (one trampoline per dispatch).
    pushes: u64,
}

impl<C: Cpu> Default for ContinuationStack<C> {
    fn default() -> Self {
        Self::new()
    }
}

/// How many trampolined calls may be waiting to return at once. A program
/// nests a few (a `RunCommand` inside a `RunCommand`, a library init that opens
/// a library): the guest stack holds one 8-byte frame for each, so only a guest
/// that resets its stack pointer without returning (a `longjmp`, a `StackSwap`
/// onto a stack that is never unwound) can pile up more, and each one costs the
/// host a boxed closure.
pub const MAX_PENDING_CONTINUATIONS: usize = 65_536;

impl<C: Cpu> ContinuationStack<C> {
    /// Whether more than [`MAX_PENDING_CONTINUATIONS`] are waiting.
    pub fn is_overfull(&self) -> bool {
        self.pending.len() > MAX_PENDING_CONTINUATIONS
    }

    /// Creates an empty stack (no continuations pending).
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            skip_epilogue: false,
            owner: 0,
            pushes: 0,
        }
    }

    /// Removes and returns the newest pending continuation `task` pushed
    /// (and its epilogue-skip flag), leaving other tasks' entries alone.
    fn pop_for(&mut self, task: u32) -> Option<(bool, Continuation<C>)> {
        let index = self
            .pending
            .iter()
            .rposition(|(_, owner, _)| *owner == task)?;
        let (skip_epilogue, _, continuation) = self.pending.remove(index);
        Some((skip_epilogue, continuation))
    }

    /// Drops every pending continuation `task` pushed: the task has ended
    /// or been `RemTask`ed inside a trampolined call, so nothing will
    /// return through the stub for it. Left behind, an entry would be
    /// popped by the next task given the same address -- amiga.lib's
    /// `CreateTask` very likely reuses the freed TCB -- and its closure
    /// would run against that task (issue #461).
    pub(crate) fn drop_owned_by(&mut self, task: u32) {
        self.pending.retain(|(_, owner, _)| *owner != task);
    }

    /// Sets the task that continuations pushed from now on belong to --
    /// see [`Self::owner`]'s doc.
    pub fn set_owner(&mut self, task: u32) {
        self.owner = task;
    }

    /// Takes (and clears) a pending epilogue-skip request -- see
    /// [`Self::skip_epilogue`]'s doc.
    pub fn take_skip_epilogue(&mut self) -> bool {
        std::mem::take(&mut self.skip_epilogue)
    }

    /// Whether `task` has a trampolined call in progress: a `tc_Switch`
    /// hook, a software interrupt, a callback into guest code.
    pub(crate) fn has_pending_for(&self, task: u32) -> bool {
        self.pending.iter().any(|entry| entry.1 == task)
    }

    /// Asks the post-dispatch epilogue to leave `pc` and `sp` alone this
    /// once, for a stub handler that has set them itself and is not one
    /// whose continuation was pushed by [`Self::trampoline_now`] (the
    /// `tc_Launch` stubs of [`crate::execlaunch`]).
    pub(crate) fn skip_epilogue_once(&mut self) {
        self.skip_epilogue = true;
    }

    /// Arranges for `subroutine_entry` to run next -- via
    /// [`Runtime::run`]'s generic post-dispatch `rts`, see this type's
    /// docs -- and for `continuation` to run, host-side, once that
    /// subroutine's own `rts` returns. Call this from inside a
    /// [`LibraryHandler`] and then return `Ok(())`; do not call it more
    /// than once per handler invocation (each call pushes one more layer
    /// of "resume here" onto the guest stack, which is only correct if
    /// exactly one is unwound per handler dispatch).
    pub fn trampoline<F>(
        &mut self,
        cpu: &mut C,
        mem: &mut C::Memory,
        subroutine_entry: u32,
        continuation: F,
    ) where
        F: FnOnce(&mut HandlerContext<'_, C>) -> Result<(), DispatchError> + 'static,
    {
        self.pushes += 1;
        let sp = cpu.address_register(AddressRegister(7));
        // Push CONTINUATION_STUB_ADDR first (deeper on the stack) so it's
        // what the subroutine's own `rts` pops once it has consumed its
        // own local pushes -- see this type's "Mechanism" doc.
        let sp = sp.wrapping_sub(4);
        mem.write_u32(sp, CONTINUATION_STUB_ADDR);
        // Then push subroutine_entry on top: the very next thing
        // Runtime::run's post-dispatch rts (for *this* handler) pops.
        let sp = sp.wrapping_sub(4);
        mem.write_u32(sp, subroutine_entry);
        cpu.set_address_register(AddressRegister(7), sp);

        self.pending
            .push((false, self.owner, Box::new(continuation)));
    }

    /// Like [`Self::trampoline`], but for a caller that is *not* a
    /// [`LibraryHandler`] mid-dispatch -- issue #237's task-switch
    /// machinery (`tc_Switch`/`tc_Launch`), called from
    /// [`Runtime::run`]'s switch handling rather than from inside a
    /// dispatched call. `trampoline` relies on the *generic* post-
    /// dispatch epilogue to pop `subroutine_entry` into `pc` once the
    /// calling handler returns; a caller with no such epilogue coming
    /// (the switch logic runs after dispatch has already completed, or
    /// in its place) has to set `pc` itself instead. Pushes only
    /// [`CONTINUATION_STUB_ADDR`] -- there is nothing left for anything
    /// else to pop off the stack.
    pub fn trampoline_now<F>(
        &mut self,
        cpu: &mut C,
        mem: &mut C::Memory,
        subroutine_entry: u32,
        continuation: F,
    ) where
        F: FnOnce(&mut HandlerContext<'_, C>) -> Result<(), DispatchError> + 'static,
    {
        self.pushes += 1;
        let sp = cpu.address_register(AddressRegister(7));
        let sp = sp.wrapping_sub(4);
        mem.write_u32(sp, CONTINUATION_STUB_ADDR);
        cpu.set_address_register(AddressRegister(7), sp);
        cpu.set_pc(subroutine_entry);

        self.pending
            .push((true, self.owner, Box::new(continuation)));
    }
}

/// The stub handler bound to [`CONTINUATION_SLOT`] at
/// [`CONTINUATION_STUB_ADDR`] -- see [`ContinuationStack`]'s docs for the
/// full trampoline mechanism this completes. Pops the most recently
/// pushed continuation off [`HandlerContext::continuations`] and runs it
/// with the current context. An empty pending stack here is always a
/// bug (see [`DispatchError::EmptyContinuationStack`]'s doc), not a
/// state a correctly-behaving trampoline user can reach.
fn continuation_stub_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    // The newest entry the *task that hit the stub* pushed -- not simply
    // the newest, which may belong to a task that switched away
    // mid-trampoline (see `ContinuationStack::owner`).
    let Some((skip_epilogue, continuation)) = ctx.continuations.pop_for(ctx.current_task) else {
        return Err(DispatchError::EmptyContinuationStack { pc: ctx.pc });
    };
    let result = continuation(ctx);
    ctx.continuations.skip_epilogue = skip_epilogue;
    result
}

/// `exec.library`'s `OpenLibrary` handler (LVO -552): `A1` = pointer to
/// the library name (C string), `D0` = requested minimum version. `D0`
/// must be captured here, before anything else touches it (`library-
/// device-loading-plan.md` §2.3's explicit ordering requirement) --
/// [`open_library_common`]'s disk-load path (`D0`-writing library calls
/// happen along the way to servicing this very call) would otherwise
/// clobber it before it's read. Returns the library's base in `D0`.
///
/// # vamos escape hatch, refined by real disk loading (L3)
///
/// Ported from vamos's own behavior (see `docs/plan.md`'s "vamos escape
/// hatches" note), refined in two stages:
///
/// - T12 first refined the naive "always auto-create a fake" version to
///   match a real distinction: **ROM-resident** libraries (`exec.library`,
///   `dos.library`, `utility.library` -- every library this runtime
///   actually implements, i.e. everything [`LibraryRegistry::lookup`]
///   already finds) are unconditionally present on any real Kickstart, so
///   those never fail here regardless of `Vfs` state.
/// - L3 (`library-device-loading-plan.md`) then replaced the fake-stub
///   fallback for anything else with a **real load attempt** when the
///   name resolves on the `Vfs`: [`crate::execlib::begin_open`] actually
///   `LoadSeg`s the file, finds its `struct Resident`, and runs the real
///   `InitResident`/`MakeLibrary`/`Open` sequence via
///   [`ContinuationStack::trampoline`] -- see [`open_library_common`]'s
///   doc for the full lookup order. The fake-stub path (below) now only
///   fires for a name that doesn't resolve on disk at all
///   ([`STANDARD_WORKBENCH_LIBRARIES`] only) or that resolves but fails
///   to load as a genuine `RTF_AUTOINIT` library (a loud, named
///   diagnostic on `stderr`, matching [`crate::intuition`]'s `Alert`
///   diagnostic posture) -- everything that used to reach the fake path
///   still can, just as a documented fallback instead of the default.
fn open_library_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(1));
    let name = String::from_utf8_lossy(&read_c_string(ctx.mem, name_ptr)).into_owned();
    let requested_version = ctx.cpu.data_register(DataRegister(0));
    open_library_common(ctx, &name, requested_version)
}

/// `exec.library`'s `OldOpenLibrary` handler (LVO -408): the pre-V36
/// single-argument form of `OpenLibrary` (`A1` = library name, no
/// version -- per `exec.doc`'s own `OldOpenLibrary` autodoc, equivalent to
/// `OpenLibrary(name, 0)`). Shares [`open_library_common`] with
/// [`open_library_handler`].
fn old_open_library_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(1));
    let name = String::from_utf8_lossy(&read_c_string(ctx.mem, name_ptr)).into_owned();
    open_library_common(ctx, &name, 0)
}

/// `exec.library`'s `TaggedOpenLibrary` handler (LVO -810, V39: `D0` =
/// tag): opens one of the ROM's standard libraries by number, without a
/// name string. Added for issue #20: the Kickstart 3.1 Shell opens
/// `dos.library` this way (`TaggedOpenLibrary(4)`) as the first thing it
/// does. It is not in the NDK 3.2 autodocs (it is a private convenience
/// of the ROM's own modules); the numbers are AROS's, which lists them from
/// the real function: 1 graphics, 2 layers, 3 intuition, 4 dos, 5 icon,
/// 6 expansion, 7 utility, 8 keymap, 9 gadtools, 10 workbench. Checked
/// against the Kickstart 3.1 ROM's own callers of this vector (`moveq
/// #tag,d0` before `jsr -810(a6)`): `console.device` asks for 8, 1 and 2
/// (keymap, graphics, layers), `layers.library` and `battclock.resource`
/// for 7 (utility), `icon.library` and `ramlib` for 4 (dos),
/// `workbench.task` for 10, `syscheck` for 3, 1 and 9 (intuition,
/// graphics, gadtools), `scsi.device` and `strap` for 6 (expansion) --
/// every one the library that module uses, and the Shell asking for 4 to
/// get dos fits. Any other tag is `NULL`. Otherwise it is
/// `OpenLibrary(name, 0)`, so a library volamos does not implement comes
/// back the way it would for that name.
fn tagged_open_library_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    const NAMES: [&str; 10] = [
        "graphics.library",
        "layers.library",
        "intuition.library",
        "dos.library",
        "icon.library",
        "expansion.library",
        "utility.library",
        "keymap.library",
        "gadtools.library",
        "workbench.library",
    ];
    let tag = ctx.cpu.data_register(DataRegister(0));
    match tag
        .checked_sub(1)
        .and_then(|i| NAMES.get(i as usize).copied())
    {
        Some(name) => open_library_common(ctx, name, 0),
        None => {
            ctx.cpu.set_data_register(DataRegister(0), 0);
            Ok(())
        }
    }
}

/// Shared `OpenLibrary`/`OldOpenLibrary` implementation
/// (`library-device-loading-plan.md` §2.3's lookup order):
///
/// 1. [`HandlerContext::registry`] hit on a [`LibraryKind::Loaded`]
///    library, from `LIBS:` or from the `--libs-dir` override: re-runs the
///    real open protocol via [`crate::execlib::reopen`] (a real library
///    maintains its own `lib_OpenCnt`, so a repeat open must genuinely call
///    its `Open` vector again, not just hand back the cached base -- see
///    `library-device-loading-plan.md` §2.4).
/// 2. With [`Runtime::enable_libs_dir_override`], `name` in the
///    [`LIBS_DIR_OVERRIDE_VOLUME`] volume: a real load via
///    [`crate::execlib::begin_open`], ahead of a `Real`/`Faked` hit; a
///    structural load failure is a hard error. Neither this tier nor tier 4
///    applies to the libraries of [`is_built_in_only_library`].
/// 3. Registry hit on a `Real`/`Faked` library: the cached base, unchanged.
/// 4. No hit: resolve `name` on the `Vfs` (full path as-is if it contains
///    `:`, else `LIBS:name`, else `name` relative to the current directory,
///    else `SYS:name` -- see the NDK `OpenLibrary` autodoc's own "A full path name for the
///    library name is legitimate" note, found needed by the real SAS/C `sc`
///    driver's `"sc:libs/sc1.library"`). A real Kickstart 3.1 and 3.2 look
///    in the current directory and in the root of `SYS:` too (measured in
///    Copperline with the library only in `TEST:Deep`, `TEST:` being the
///    boot volume: the bare `x` opened from `TEST:Deep`, and `Deep/x` from
///    `TEST:`, from `TEST:Deep` and from `RAM:`, which has no `Deep`), which
///    a door game that keeps its libraries in `Libs/` beside itself depends
///    on.
///    If it resolves, attempt a real load via [`crate::execlib::
///    begin_open`] -- on success the open is now running asynchronously
///    (via the trampoline primitive) and this handler returns
///    immediately, `D0` untouched (a later continuation sets it). On a
///    *structural* load failure (no `Resident`, a non-`AUTOINIT` one with
///    a `NULL` `rt_Init`, a `.device` opened by mistake, ...)
///    this prints one loud, named `stderr` line and falls back to the
///    fake-stub path below, so every previously-working case (a corpus
///    binary that doesn't yet get a real load) keeps working.
/// 5. Not resolved on the `Vfs` (or no `Vfs` at all): [`STANDARD_WORKBENCH_
///    LIBRARIES`] names still fake-succeed unconditionally (see
///    [`open_library_handler`]'s doc); everything else fails (`D0` = `0`).
fn open_library_common<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name: &str,
    requested_version: u32,
) -> Result<(), DispatchError> {
    // The built-in AHI driver, by any of the names AHI and ARI use for it
    // (`DEVS:AHI/volamos.audio` is a path, which is not a file).
    let name = match ctx
        .dos
        .audio
        .enabled()
        .then(|| crate::audio::canonical_library_name(name))
        .flatten()
    {
        Some(canonical) => canonical,
        None => name,
    };
    // Never a file, however it is spelled. A real Kickstart finds a library in
    // its list by the part of the name after any path, and case matters there
    // (issue #553): `LIBS:dos.library` is the built-in one, and `DOS.library`
    // is none.
    let built_in_only = is_built_in_only_library(name);
    let name = if built_in_only {
        crate::execlib::leaf_name(name)
    } else {
        name
    };
    // A library already loaded from disk, from `LIBS:` or from the
    // `--libs-dir` override below, is opened again, as exec finds it in its
    // library list: loading it again would give it a second copy of its
    // code and data. Nothing below changes the registry before it returns,
    // so `known` stays valid for the `Real`/`Faked` check after the override.
    // By whatever spelling: `LIBS:foo.library` and `foo.library` are one
    // library, as on a real Kickstart (issue #553). A loaded library is
    // registered under the part of its name after any volume or directory.
    // A library another task is in the middle of loading is that task's to
    // finish, and this one waits for it (issue #552): real exec loads one
    // library at a time, in ramlib, and the second opener gets the first's
    // base. It re-enters this call from scratch once the load is over.
    loop {
        let leaf = crate::execlib::leaf_name(name);
        if let Some((base, LibraryKind::Loaded)) = ctx.registry.lookup(leaf) {
            return crate::execlib::reopen(ctx, name, base, requested_version);
        }
        let Some(owner) = ctx.registry.loading_task(leaf) else {
            break;
        };
        if owner == ctx.current_task {
            break;
        }
        if !ctx.tasks.is_known(owner) {
            // The task that was loading it is gone (removed in its init):
            // the load will never finish, so it is not one.
            ctx.registry.finish_loading(leaf);
            break;
        }
        if ctx
            .tasks
            .block_current_on_load(ctx.cpu, ctx.mem, ctx.trap_pc)
            .is_ok()
        {
            return Ok(());
        }
        // Nothing else is runnable: only a timer (a `Delay` in the init
        // routine) can let the load go on.
        if !ctx.timers.fire_earliest(ctx.mem, ctx.tasks) {
            return Err(DispatchError::HandlerFailed {
                library: "exec.library".to_string(),
                lvo: -552,
                handler_name: "OpenLibrary".to_string(),
                message: format!(
                    "OpenLibrary({name:?}) would deadlock: another task is loading it, but \
                     no task is runnable and no pending timer could let that load finish"
                ),
            });
        }
    }
    let known = ctx.registry.lookup(name);

    // `--libs-dir` override (see [`Runtime::enable_libs_dir_override`]):
    // checked before everything else below, including a `Real`/`Faked`
    // registry hit (but after a `Loaded` one, above) -- the whole point of this flag is to let a real
    // disk-loaded library stand in for this runtime's own native
    // implementation of the *same* name. A miss here (the override
    // directory doesn't have this library) falls straight through to
    // the normal resolution below, unchanged. A hit that fails to load
    // is a hard error, not a fallback to the fake-stub path below --
    // unlike the ordinary tier 2 case, this file was explicitly
    // pointed at by the user, so a structural failure here is much
    // more likely a real mistake worth surfacing loudly than a
    // not-yet-real-loadable corpus binary to keep working around.
    if ctx.dos.libs_dir_override && !built_in_only {
        let override_path = format!("{LIBS_DIR_OVERRIDE_VOLUME}:{name}");
        let present = ctx
            .dos
            .vfs
            .as_ref()
            .is_some_and(|vfs| vfs.resolve(&override_path, ResolveMode::MustExist).is_ok());
        if present {
            return match crate::execlib::begin_open(
                ctx,
                name,
                &override_path,
                requested_version,
                crate::execlib::OpenKind::Library,
            )? {
                crate::execlib::LoadAttempt::Started => Ok(()),
                crate::execlib::LoadAttempt::StructuralFailure(reason) => {
                    Err(DispatchError::HandlerFailed {
                        library: "exec.library".to_string(),
                        lvo: -552,
                        handler_name: "OpenLibrary".to_string(),
                        message: format!(
                            "--libs-dir override for {name:?} ({override_path}) failed to \
                             load: {reason}"
                        ),
                    })
                }
            };
        }
    }

    if let Some((base, kind)) = known {
        // An auto-created stub accepts any version, on every open, as on its
        // first (it is a stand-in to keep a program running, with no real
        // version to check): the second open of `OpenLibrary("x.library", 99)`
        // no longer comes back `NULL` where the first got a base.
        if kind == LibraryKind::Faked {
            *ctx.call_detail = Some(format!(
                "library {name:?} -> base {base:#010x} (fake, unimplemented)"
            ));
            ctx.cpu.set_data_register(DataRegister(0), base);
            return Ok(());
        }
        // Real Kickstart checks `lib_Version` with a 68000 `CMP.W`, so
        // only the low word of `requested_version` matters -- same
        // reasoning as `execlib::after_init`/`reopen`'s matching check
        // for disk-loaded libraries (issue #92). This `Real`/`Faked`
        // registry hit has no equivalent call-through-a-vector step to
        // attach the check to (there's no real `Open` vector to run),
        // so it's done directly here instead of being shared with
        // `execlib`'s trampoline-based checks.
        let lib_version = u32::from(ctx.mem.read_u16(base.wrapping_add(LIB_VERSION_OFFSET)));
        let requested_version_word = requested_version as u16 as u32;
        if lib_version < requested_version_word {
            *ctx.call_detail = Some(format!(
                "library {name:?} -> NULL (version {lib_version} < requested {requested_version_word})"
            ));
            ctx.cpu.set_data_register(DataRegister(0), 0);
            return Ok(());
        }
        *ctx.call_detail = Some(format!("library {name:?} -> base {base:#010x} (real)"));
        ctx.cpu.set_data_register(DataRegister(0), base);
        return Ok(());
    }

    if built_in_only {
        *ctx.call_detail = Some(format!("library {name:?} -> NULL (case of the name)"));
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    // Not a ROM-resident library this runtime implements: on real
    // AmigaOS this is a disk-based library, only openable if it
    // actually exists on the searched disk -- see this function's doc
    // comment. A name already containing a `:` is a caller-supplied full
    // path and must be resolved as-is, *not* prefixed with `LIBS:`.
    // Exception: a handful of standard Workbench 3.1 libraries (see
    // [`STANDARD_WORKBENCH_LIBRARIES`]) ship on every real install and
    // are treated as always present.
    let exists = |path: &str, file_only: bool| {
        ctx.dos
            .vfs
            .as_ref()
            .and_then(|vfs| vfs.resolve(path, ResolveMode::MustExist).ok())
            .is_some_and(|host| !file_only || host.is_file())
    };
    let (search_path, resolves_on_disk) = if name.contains(':') {
        (name.to_string(), exists(name, true)) // a directory is no library
    } else {
        // `LIBS:` first, so nothing that opened before opens differently;
        // then the name as given, which the file system takes relative to
        // the current directory, and then the root of `SYS:` -- the last two
        // only for a file, since a directory is no library.
        let in_libs = format!("LIBS:{name}");
        let in_sys = format!("SYS:{name}");
        if exists(&in_libs, true) {
            (in_libs, true)
        } else if exists(name, true) {
            (name.to_string(), true)
        } else if !name.starts_with('/') && exists(&in_sys, true) {
            // Not a name that goes to a parent: `/Deep/x` opened from the
            // current directory's parent only, never from the root of `SYS:`.
            (in_sys, true)
        } else {
            (in_libs, false)
        }
    };

    if resolves_on_disk {
        match crate::execlib::begin_open(
            ctx,
            name,
            &search_path,
            requested_version,
            crate::execlib::OpenKind::Library,
        )? {
            crate::execlib::LoadAttempt::Started => return Ok(()),
            crate::execlib::LoadAttempt::StructuralFailure(reason)
                if ctx.registry.is_cpu_library(name) =>
            {
                // A stand-in has no handlers to install: the prologue's
                // open fails, and the run stops with that.
                eprintln!("volamos: OpenLibrary {name:?} ({search_path}): {reason}");
                *ctx.call_detail = Some(format!("library {name:?} -> NULL ({reason})"));
                ctx.cpu.set_data_register(DataRegister(0), 0);
                return Ok(());
            }
            crate::execlib::LoadAttempt::StructuralFailure(reason) => {
                // Loud, unconditional stderr note -- same posture as
                // crate::intuition's Alert diagnostic -- naming exactly
                // which library and why the real load didn't happen,
                // before falling back to the fake-stub path below.
                eprintln!(
                    "volamos: OpenLibrary {name:?} ({search_path}): {reason} -- falling back \
                     to an unimplemented fake library"
                );
            }
        }
    } else if !STANDARD_WORKBENCH_LIBRARIES.contains(&name) {
        *ctx.call_detail = Some(format!("library {name:?} -> NULL (not found on disk)"));
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    let size = FAKE_LIB_JUMP_TABLE_SIZE;
    let block = ctx
        .heap
        .alloc(&mut *ctx.mem, size + LIB_STRUCT_SIZE)
        .map_err(|e| DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -552,
            handler_name: "OpenLibrary".to_string(),
            message: format!("couldn't auto-create fake library {name:?}: {e}"),
        })?;
    let base = block.wrapping_add(size);

    let mut addr = block;
    while addr < base {
        ctx.mem.write_u16(addr, 0xA000 | FAKE_LIB_SLOT);
        addr = addr.wrapping_add(2);
    }
    // A real disk-loaded library's base points at a genuine `struct
    // Library` header (positive offsets from `base`), not just a jump
    // table (negative offsets) -- a caller that reads `lib_Version`/
    // `lib_Node.ln_Type` directly before deciding how to use the library
    // (a real, common pattern; found via the real `PhxAss` assembler,
    // which reads a version-gated field here before dispatching through
    // one of the IEEE math libraries) needs a real-looking header, not
    // whatever happened to be sitting in the next heap allocation.
    write_library_node(ctx.mem, base);

    ctx.registry.register_fake(name, base, size);
    *ctx.call_detail = Some(format!(
        "library {name:?} -> base {base:#010x} (fake, unimplemented)"
    ));
    ctx.cpu.set_data_register(DataRegister(0), base);
    Ok(())
}

/// `exec.library`'s `CloseLibrary` handler (LVO -414): `A1` = library
/// base. Real `CloseLibrary` tolerates a `NULL` base (`exec.doc`'s
/// `CloseLibrary` autodoc doesn't special-case it, but every real caller
/// does -- and RKRM's own sample idiom is `if (lib) CloseLibrary(lib)`,
/// so a stray unconditional call is common enough to be worth not
/// crashing on) -- stays a no-op for that case, same as before this
/// phase.
///
/// For anything else: [`LibraryKind::Real`]/[`LibraryKind::Faked`] bases
/// (this runtime's own emulated libraries, and vamos-style auto-created
/// stubs) also stay a no-op -- neither is backed by a real Close vector,
/// and this runtime doesn't refcount their opens. A library loaded from
/// disk or added with `AddLibrary` ([`LibraryRegistry::close_base`]) gets
/// the real protocol (`library-device-loading-plan.md` §2.4): [`crate::
/// execlib::begin_close`] trampolines into the library's own Close vector
/// and interprets its result (stay resident, or a delayed-expunge segList
/// to unload).
///
/// As in exec, the Close vector is called through the base the caller
/// passes (AROS's `rom/exec/closelibrary.c`: `AROS_LVO_CALL0(BPTR, struct
/// Library *, library, 2, )`), which may be a per-opener base the
/// library's Open returned. Any other base is ignored, where exec would
/// jump through it: one that is not a library, or a per-opener base that
/// has already been closed.
fn close_library_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let base = ctx.cpu.address_register(AddressRegister(1));
    if base == 0 {
        return Ok(());
    }
    let Some(name) = ctx.registry.close_base(base) else {
        return Ok(());
    };
    // A device's Close takes an I/O request: `CloseDevice` is the call for it.
    if name.starts_with(crate::execlib::DEVICE_KEY_PREFIX) {
        return Ok(());
    }
    crate::execlib::begin_close(ctx, &name, base)
}

/// The shared handler bound to [`FAKE_LIB_SLOT`]: every vector of every
/// auto-created fake library (see [`open_library_handler`]) traps here.
/// Resolves [`HandlerContext::pc`] back to the owning fake library's
/// name and LVO offset via [`LibraryRegistry::resolve_fake`], then fails
/// the call with a diagnostic naming it -- this is where the vamos
/// escape hatch's "clear diagnostic on first real use" guarantee is
/// actually produced.
fn fake_lib_vector_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let (library, lvo) = match ctx.registry.resolve_fake(ctx.pc) {
        Some((name, lvo)) => (name.to_string(), lvo),
        None => ("<unresolved fake library>".to_string(), 0),
    };
    Err(DispatchError::HandlerFailed {
        library,
        lvo,
        handler_name: "<unimplemented>".to_string(),
        message: "call into an auto-created fake library (OpenLibrary of a library name this \
                  runtime doesn't implement); this vector isn't emulated"
            .to_string(),
    })
}

/// The `dos.library` `PutStr` handler: writes the NUL-terminated string
/// pointed to by `D1` to `ctx.out` verbatim (no newline added; the guest
/// string already contains one if it wants one), and returns 0 (success)
/// in `D0`, matching real `PutStr`'s "0 on success, -1 (`EOF`) on
/// failure" contract. Never fails on the host side (a write error would
/// only happen if the sink itself errors, which we don't expect for an
/// in-memory buffer or stdout); it maps such a failure to `HandlerFailed`
/// rather than panicking.
///
/// Superseded in [`Runtime::new`]'s actual registration by T10's
/// [`crate::dosfile`]-based `PutStr` (written through `Output()`, per
/// the T7 table); kept here (`#[cfg(test)]`) because this module's own
/// tests still use it directly to exercise [`LibraryTable::register`]/
/// [`LibraryTable::register_by_name`] mechanics independent of
/// `DosState`.
#[cfg(test)]
fn putstr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ptr = ctx.cpu.data_register(DataRegister(1));
    let bytes = read_c_string(ctx.mem, ptr);
    ctx.out
        .write_all(&bytes)
        .map_err(|e| DispatchError::HandlerFailed {
            library: "dos.library".to_string(),
            lvo: LVO_PUTSTR,
            handler_name: "PutStr".to_string(),
            message: e.to_string(),
        })?;
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// Errors [`Runtime::run`] can report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// A library call couldn't be serviced; see [`DispatchError`].
    Dispatch(DispatchError),
    /// The CPU stopped for a reason a running guest program shouldn't
    /// trigger via the fake jump table (an F-line trap, `TRAP #n`,
    /// `BKPT #n`, or an illegal instruction executed outside the jump
    /// table, or the backend halting itself, e.g. via `STOP`).
    UnexpectedStop { reason: String, pc: u32 },
    /// A [`crate::cpu::RunLimits`] limit stopped the run (issue #453):
    /// `pc` is the next instruction the guest would have run, and
    /// `instructions` how many the whole run had retired.
    LimitReached {
        kind: crate::cpu::LimitKind,
        pc: u32,
        instructions: u64,
    },
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::Dispatch(e) => write!(f, "{e}"),
            RuntimeError::UnexpectedStop { reason, pc } => {
                write!(f, "unexpected CPU stop at {pc:#010x}: {reason}")
            }
            RuntimeError::LimitReached {
                kind,
                pc,
                instructions,
            } => match kind {
                crate::cpu::LimitKind::Instructions => write!(
                    f,
                    "instruction limit reached after {instructions} instructions, at {pc:#010x}"
                ),
                crate::cpu::LimitKind::Stopped => {
                    write!(
                        f,
                        "stopped after {instructions} instructions, at {pc:#010x}"
                    )
                }
            },
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<DispatchError> for RuntimeError {
    fn from(e: DispatchError) -> Self {
        RuntimeError::Dispatch(e)
    }
}

/// Stop conditions for [`Runtime::run_debug`].
///
/// Not `Copy`: the budget is decremented in place, and a copy would
/// keep the stale count.
#[derive(Debug)]
pub struct DebugLimits<'a> {
    /// Return before the instruction at any of these addresses
    /// ([`DebugStop::Breakpoint`]).
    pub breakpoints: &'a [u32],
    /// Return once this many instructions have executed
    /// ([`DebugStop::BudgetExhausted`]). Decremented in place, so the
    /// caller can read the remainder. With 0, no guest instruction runs:
    /// on a runtime stub, only the stub's trap.
    ///
    /// A library call serviced by the host counts as one instruction.
    /// Guest code run by a call (a hook, a disk library's function, an
    /// interrupt server) is counted normally, and breakpoints in it
    /// stop. The runtime's stubs, which such code returns through, are
    /// not counted and never reported as a stop.
    pub budget: u64,
    /// Return after the first library call that ends past this time,
    /// also with [`DebugStop::BudgetExhausted`].
    ///
    /// The budget bounds the time spent in guest instructions, but not
    /// in library calls: a guest that sleeps in `Delay` between a few
    /// instructions would take days to exhaust a budget sized for a
    /// fraction of a second. A caller that must poll something else
    /// meanwhile, such as a debugger's connection, sets both.
    pub deadline: Option<Instant>,
}

/// Whether `pc` is one of the runtime's stubs. Guest code returns
/// through them, and they are hidden from a debugger.
pub fn is_runtime_stub(pc: u32) -> bool {
    matches!(
        pc,
        EXIT_STUB_ADDR
            | CONTINUATION_STUB_ADDR
            | TASK_EXIT_STUB_ADDR
            | LAUNCH_RETURN_STUB_ADDR
            | LAUNCH_POINT_STUB_ADDR
            | DEFAULT_TRAP_CODE_ADDR
    ) || trap_entry_vector(pc).is_some()
}

/// Why [`Runtime::run_debug`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugStop {
    /// The guest program ended, with this exit code.
    Exited(i32),
    /// Execution reached a breakpoint. The instruction there has not
    /// executed.
    Breakpoint {
        /// The breakpoint's address, which is the current program counter.
        pc: u32,
    },
    /// The budget is exhausted, or the deadline passed.
    BudgetExhausted,
    /// An instruction made the first sanitizer violation at its PC (a site
    /// of the report): its repeats do not stop. The access has happened,
    /// and the program counter is the next instruction, which has not
    /// executed. A library call's own accesses do not stop. Resuming
    /// continues the program, and the violation stays in the report at
    /// exit.
    Violation(crate::sanitize::Violation),
}

/// Start-up configuration for [`Runtime::new`]: everything about a guest
/// program invocation that isn't already implied by the loaded hunks
/// themselves (the CPU and memory are supplied separately).
///
/// Introduced in T12 to replace the fixed `new(cpu, mem, entry)`
/// signature Phase 1 had -- the one deliberately cross-cutting API
/// change T12 owns (see `docs/plan.md`'s T12 entry): threading real
/// guest command-line arguments through, and deriving the heap's start
/// address from where the loaded program actually ends (see the
/// `guestmem` module docs) instead of Phase 1's fixed placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartConfig {
    /// Guest address to start executing at (typically
    /// [`crate::loader::LoadResult::entry`]).
    pub entry: u32,
    /// The first guest address *after* every loaded hunk (typically
    /// [`crate::loader::LoadResult::end`]). The guest heap starts here
    /// (rounded up to a 4-byte boundary), so it never overlaps the
    /// loaded program image.
    pub load_end: u32,
    /// The guest program's command-line arguments (not including the
    /// program name itself, matching `argv[1..]` convention), passed
    /// per AmigaOS startup convention: joined with spaces into a single
    /// buffer allocated on the guest heap, `A0` = pointer to it, `D0` =
    /// its length (see [`Runtime::new`]'s doc for the exact framing).
    pub args: Vec<String>,
    /// Overrides [`Self::args`] entirely: the exact bytes to place in the
    /// command-line buffer, with nothing joined/quoted/`'\n'`-appended --
    /// used by `RunCommand`'s host-side runner, since the real
    /// `RunCommand(seg, stack, argptr, argsize)` call (`dos.library`)
    /// passes its caller's `argptr`/`argsize` straight through to `A0`/
    /// `D0` verbatim (per the AmigaDOS Manual's own wording: "the CPU
    /// register a0 is loaded with argptr and register d0 is filled with
    /// argsize") -- unlike ordinary CLI/`System()`/`Execute()` startup,
    /// which does synthesize a normal `'\n'`-terminated command line from
    /// a list of separate arguments. `None` (the default) keeps today's
    /// [`Self::args`]-based construction unchanged. [`Runtime::new`] still
    /// appends one defensive `NUL` after either buffer, same as always --
    /// see its own doc for why.
    pub raw_command_line: Option<Vec<u8>>,
    /// Size in bytes of the guest stack region reserved at the top of
    /// guest memory (Phase 3 stage 6; threaded from the CLI's `--stack`
    /// flag). [`Runtime::new`] clamps this up to
    /// [`crate::guestmem::MIN_STACK_SIZE`] rather than erroring on a
    /// too-small value -- mirrors real AmigaOS, which silently clamps a
    /// requested stack size to its own minimum (`AmigaDOS`'s
    /// `Run`/`RunCommand`/`CreateNewProc` all do this) rather than
    /// failing the whole program launch over it. Defaults to
    /// [`crate::guestmem::DEFAULT_STACK_SIZE`] via [`StartConfig::default`],
    /// so existing call sites that only care about `entry`/`load_end`/
    /// `args` can add `..StartConfig::default()` (or `..Default::default()`)
    /// to their struct literal instead of naming this field explicitly.
    pub stack_size: u32,
    /// Value to write into `ExecBase.AttnFlags` ([`EXEC_BASE_ATTNFLAGS_OFFSET`]):
    /// the real, documented way guest code detects which CPU/FPU is
    /// installed (`AFF_68010`/`AFF_68020`/.../`AFF_68881`/`AFF_FPU40`/
    /// `AFF_68060`, `exec/execbase.h`). The caller (the CLI's `--cpu`/
    /// `--fpu` flags) computes this from whatever [`crate::backend::
    /// M68kCpu`](crate::backend::M68kCpu) it built -- `Runtime`/
    /// `StartConfig` don't otherwise know or care which concrete
    /// [`Cpu`] backend/model is in use. Defaults to `0` (a plain
    /// M68000, no FPU -- `M68kCpu::new`'s own default), matching every
    /// AttnFlags-unaware call site's existing behavior unchanged.
    pub attn_flags: u16,
    /// The guest program's own name, written into the fake process's
    /// `pr_CLI`'s `cli_CommandName` (a `BSTR`) -- see
    /// [`crate::exectask::create_current_task`] and
    /// [`crate::dosfile::get_program_name_handler`]. Real AmigaOS's
    /// `dos.library`'s `GetProgramName()` reads exactly this field.
    /// Defaults to empty, matching every call site that doesn't care
    /// (an empty `cli_CommandName` is a legal, if uninformative, BSTR --
    /// unlike `pr_CLI` itself, which must be non-`NULL`, see
    /// [`crate::exectask::PR_CLI_OFFSET`]'s doc).
    pub program_name: String,
    /// The memory map the guest's RAM follows (issue #332): which
    /// address ranges are chip, slow, fast, ... RAM, so `AllocMem`
    /// requirements, `AvailMem` and `TypeOfMem` can tell them apart.
    /// `None` (the default, and every call site that predates the
    /// layout) derives the legacy layout from the memory's size: chip
    /// RAM for the first 2 MiB and one accelerator-class block above it
    /// ([`crate::memmap::MemoryLayout::legacy_exact`]).
    pub memory_layout: Option<crate::memmap::MemoryLayout>,
}

impl Default for StartConfig {
    fn default() -> Self {
        Self {
            entry: 0,
            load_end: 0,
            args: Vec::new(),
            raw_command_line: None,
            stack_size: DEFAULT_STACK_SIZE,
            attn_flags: 0,
            program_name: String::new(),
            memory_layout: None,
        }
    }
}

/// What a runtime has mounted, as a nested one is given it: the
/// `scsi.device` units and the volumes held on disks.
#[derive(Clone, Default)]
pub struct SharedMounts {
    pub disks: Vec<crate::scsidev::SharedDisk>,
    pub volumes: Vec<crate::dosdev::DeviceVolume>,
    /// The volume (an index into `volumes`) and service lock of the current
    /// directory, when it is on one: a child starts there. It is where the
    /// process is when it starts the child
    /// ([`crate::dosseg::SystemRequest::device_cwd`]), which a
    /// [`Runtime::shared_mounts`] taken before the guest ran does not know.
    pub cwd: Option<(usize, u32)>,
    /// The command path (`cli_CommandDir`) a child's CLI starts with, as
    /// Amiga paths ([`crate::dosseg::SystemRequest::command_dirs`]).
    pub command_dirs: Vec<String>,
}

/// Ties a [`Cpu`] backend, its guest memory, and a [`LibraryTable`]
/// together to run a loaded program to completion.
///
/// Construction sets up:
/// - `A6` = [`DOS_LIBRARY_BASE`]. This is a compatibility seed, *not*
///   how a real AmigaOS program finds a library base: real startup code
///   reads [`EXEC_LIBRARY_BASE`] from [`ABS_EXEC_BASE_ADDR`] (guest
///   address 4) and calls `OpenLibrary("dos.library", 0)` itself, both
///   of which are also fully wired up (see [`open_library_handler`]).
///   `A6` is seeded anyway because the Phase 1 `hello` fixture (and its
///   tests) call straight into `-948(a6)` without ever calling
///   `OpenLibrary` first; T14 updates the fixtures to use the real
///   `OpenLibrary` flow, at which point this seed becomes redundant but
///   still harmless (real programs overwrite `A6` themselves before
///   using it).
/// - Guest address 4 ([`ABS_EXEC_BASE_ADDR`]) = [`EXEC_LIBRARY_BASE`].
/// - `A7` (the stack pointer) at the top of guest memory, with
///   [`EXIT_STUB_ADDR`] pre-pushed as the return address so the guest's
///   own final `rts` lands on the exit sentinel (see module docs).
/// - `A0`/`D0` = the guest command-line buffer/length (see
///   [`Runtime::new`]).
/// - `PC` = the program's entry point.
pub struct Runtime<C: Cpu> {
    cpu: C,
    mem: C::Memory,
    table: LibraryTable<C>,
    heap: GuestHeap,
    registry: LibraryRegistry,
    pub(crate) dos: DosState,
    /// Guest address of the fake "current task" struct -- see
    /// [`HandlerContext::current_task`] and [`crate::exectask`]. Always
    /// equal to `tasks.current()`; kept as its own field (rather than
    /// calling `self.tasks.current()` everywhere) because it predates
    /// [`TaskScheduler`] (issue #121) and most of this struct's methods
    /// already take it as a plain `u32`.
    task: u32,
    /// Cooperative task-switching state -- see [`crate::taskswitch`]'s
    /// module doc and [`HandlerContext::tasks`].
    tasks: TaskScheduler,
    /// The trampoline primitive's host-side pending-continuation stack
    /// -- see [`ContinuationStack`]'s docs. Held as its own field
    /// (rather than inside `registry`) for the aliasing/generics reasons
    /// documented there.
    continuations: ContinuationStack<C>,
    /// Host-side `bsdsocket.library` state -- see
    /// [`HandlerContext::bsdsocket`]'s doc for why this field always
    /// exists regardless of whether [`Self::enable_bsdsocket`] was ever
    /// called.
    bsdsocket: BsdSocketState,
    /// Host-side `intuition.library` state -- see
    /// [`HandlerContext::intuition`]'s doc.
    intuition: crate::intuition::IntuitionState,
    /// Host-side `timer.device` state -- see [`HandlerContext::
    /// timers`]'s doc.
    timers: exectask::PendingTimers,
    /// The host devices -- see [`HandlerContext::devices`]'s doc.
    devices: crate::execio::DeviceRegistry<C>,
    /// `scsi.device`'s units -- see [`HandlerContext::disks`].
    disks: crate::scsidev::ScsiDevice,
    /// Whether the program called `ColdReboot`, which ended the run.
    cold_reboot: bool,
    /// When the running task's time slice ends (issue #461): armed while
    /// another task of equal or higher priority is `Ready`
    /// ([`TaskScheduler::has_ready_rival`]), cleared at every committed
    /// switch, and one of the two deadlines [`Cpu::set_preempt_deadline`]
    /// is given (the other is the earliest pending timer). Counted from
    /// when the rival appeared, not from the last library call, so a
    /// task that keeps calling the system still gets sliced -- see
    /// [`QUANTUM`].
    quantum_end: Option<Instant>,
    /// When [`Self::run`] next stops a task that runs without trapping
    /// to look for a host break ([`HOST_BREAK_POLL`]), while there is
    /// more than one task. Kept here and re-armed only once it has
    /// passed, so the deadline [`Cpu::set_preempt_deadline`] is given
    /// stays the same from one library call to the next: a changed one
    /// costs the backend a deadline check at its next batch.
    host_break_poll: Option<Instant>,
    /// When the running task's `tc_Launch` is next called as if exec had
    /// interrupted and resumed it ([`LAUNCH_TICK`], issue #615).
    launch_poll: Option<Instant>,
    /// [`LAUNCH_TICK`], or what a test sets.
    launch_tick: std::time::Duration,
    /// Opt-in (see [`Self::enable_host_break_folding`]) for whether
    /// [`Self::run`]'s dispatch loop calls
    /// [`exectask::fold_pending_host_break`] on every trap. Defaults to
    /// `false`: [`exectask::PENDING_HOST_BREAK`] is a process-global
    /// `static` (it has to be, so the `SIGINT`/`SIGTERM` handler can
    /// reach it from anywhere), so an unconditional fold here would let
    /// *any* `Runtime` in the process -- including every unrelated
    /// test's own short-lived one, running concurrently on another
    /// thread -- clobber a flag some other `Runtime` was relying on
    /// (issue #210). Only a real CLI invocation (which actually wants
    /// `Ctrl-C` to reach the guest as `SIGBREAKF_CTRL_C`) should call
    /// `enable_host_break_folding`.
    host_break_folding: bool,
    /// Opt-in (see [`Self::enable_stack_report`]) for whether [`Self::run`]'s
    /// dispatch loop updates [`Self::stack_usage`] on every trap. Off by
    /// default: it costs a `BTreeMap` lookup per dispatched library call,
    /// which every run that doesn't want the report shouldn't pay for.
    stack_report_enabled: bool,
    /// Stacks programs have switched themselves to, by task: the block
    /// (`lo`, `hi`) that `A7` was found in outside the task's own stack. See
    /// [`Self::check_stack`].
    private_stacks: HashMap<u32, (u32, u32)>,
    /// The address of the [`DebugStop::Breakpoint`] the last
    /// [`Self::run_debug`] returned, if any: resuming from it executes
    /// the instruction under the breakpoint.
    stopped_at_breakpoint: Option<u32>,
    /// The vector of a retried call that the last [`Self::run_debug`]
    /// stopped on before the retry: a `run_debug` that starts there
    /// performs it, without reporting a breakpoint on the vector again.
    /// Separate from [`Self::stopped_at_breakpoint`], which
    /// [`Self::forget_breakpoint_stop`] clears.
    parked_retry: Option<u32>,
    /// A sanitizer violation whose instruction went to a runtime stub (a
    /// hook's `rts`): the stub is hidden from a debugger, which stops at
    /// it once the stub's trap has run.
    stub_violation: Option<crate::sanitize::Violation>,
    /// The address of the trap being handled, or of the last one
    /// handled: see [`Self::failure_pc`].
    trap_pc: u32,
    /// `--timeout`/`--max-instructions` (issue #453), shared with the
    /// CPU: see [`Self::set_run_limits`].
    run_limits: crate::cpu::RunLimits,
    /// Per-stack-region high-water-mark tracking for `--stack-report`
    /// (issue #(TBD)), keyed by `sp_lower` -- a stack's own heap
    /// allocation address, not the owning task -- because a single task
    /// can run on more than one distinct stack over its lifetime
    /// (`StackSwap`); keying by task would conflate usage across
    /// unrelated stacks into one misleading number. Updated at the exact
    /// point `Runtime::check_stack` already reads `A7` and the
    /// current task's `tc_SPLower`/`tc_SPUpper` fresh from guest memory,
    /// so this sees the same real-time picture that check does (including
    /// after a `StackSwap`). Empty unless [`Self::enable_stack_report`]
    /// was called. See [`Self::stack_usage_report`].
    stack_usage: BTreeMap<u32, StackUsageEntry>,
    /// The `BPTR` seglist [`Self::load_top_level_program`] loaded, `0`
    /// before it ran: [`Self::start_as_workbench`] hands it to the
    /// program as `sm_Segment`.
    top_seglist: u32,
    /// The `WBStartup` message [`Self::start_as_workbench`] posted, `0`
    /// for a shell start -- see [`Self::workbench_message_replied`].
    wb_message: u32,
    /// The startup `DosPacket` [`Self::start_as_shell`] built (`0` for any
    /// other start): the Shell replies it as it ends, with the last
    /// command's return code in `dp_Res1`.
    shell_packet: u32,
    /// [`Runtime::prepare_cpu_library`]'s result cell: the guest address of
    /// the longword the prologue stores `OpenLibrary`'s result in, or `0`
    /// when no CPU library was asked for.
    cpu_library_cell: u32,
    /// The name [`Runtime::prepare_cpu_library`] opens the CPU library by,
    /// which is how its segments are found again
    /// ([`Runtime::exempt_cpu_library_from_sanitizer`]).
    cpu_library_name: Option<String>,
}

/// One distinct stack region's high-water mark, as reported by
/// [`Runtime::stack_usage_report`]. "Distinct" means a unique `sp_lower`
/// -- the stack's own heap-allocation address -- not a task: see
/// [`Runtime::stack_usage`]'s doc for why a `StackSwap`-using task can
/// own more than one of these over its lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackUsageEntry {
    /// The stack region's lower bound (`tc_SPLower`/`stk_Lower`) -- also
    /// this entry's own key, and the address `GuestHeap` originally
    /// allocated the stack block at.
    pub sp_lower: u32,
    /// The stack region's upper bound (`tc_SPUpper`/`stk_Upper`), as most
    /// recently observed -- real AmigaOS never moves a stack's bounds
    /// without a `StackSwap` registering a different region entirely, so
    /// this is constant for the life of this entry in practice.
    pub sp_upper: u32,
    /// The lowest `A7` ever observed on this stack region, at the
    /// trap-dispatch-boundary granularity `Runtime::check_stack`'s
    /// own doc already describes (a guest that recurses deep without
    /// ever making a library call won't have its true minimum seen until
    /// its next trap, if any) -- so this is a lower bound on how far the
    /// guest's own stack pointer *could* have gone unobserved, not a
    /// guarantee it didn't go further.
    pub min_a7_seen: u32,
    /// The most recent task address observed running on this stack
    /// region -- display-only (e.g. to tell a `CreateNewProc` child's
    /// stack apart from the main task's in a multi-task report), not
    /// part of this entry's identity.
    pub task: u32,
}

impl StackUsageEntry {
    /// Bytes used at this stack region's deepest observed point --
    /// `sp_upper - min_a7_seen`, since a descending stack's "used" bytes
    /// are everything above the lowest `A7` it ever reached.
    pub fn bytes_used(&self) -> u32 {
        self.sp_upper - self.min_a7_seen
    }

    /// This stack region's total size -- `sp_upper - sp_lower`, the same
    /// size `GuestHeap::alloc`/`CreateNewProc`/a guest's own
    /// `StackSwap`-provided region was given.
    pub fn bytes_total(&self) -> u32 {
        self.sp_upper - self.sp_lower
    }
}

/// A single trapped library call, reported to an optional trace callback
/// so a CLI's `--verbose` flag can log it.
pub type TraceEvent = CallInfo;

/// Appends `arg` to `out`, wrapped in AmigaDOS `ReadArgs`-syntax double
/// quotes (escaping `"` as `*"`, `*` as `**`, and a literal newline as
/// `*n`, matching
/// `crate::dosargs`'s own quoted-item decoder exactly) if it contains
/// any character that would otherwise split it into multiple tokens or
/// be misread (whitespace, `;`, `"`, `*`) or if it's empty (an empty
/// *unquoted* item isn't a token at all). Left completely unchanged
/// otherwise, so the overwhelming majority of ordinary, single-word
/// arguments are unaffected. `=` alone does not quote: `KEY=value`
/// typed into a shell is a keyword and its value, and a host argument
/// spelled the same means the same.
///
/// An argument is Latin-1 by the time it reaches the guest (see
/// [`command_line`]), not necessarily UTF-8, so this works on bytes.
fn quote_arg_bytes(arg: &[u8], out: &mut Vec<u8>) {
    let needs_quoting = arg.is_empty()
        || arg
            .iter()
            .any(|b| matches!(b, b' ' | b'\t' | b'\n' | b';' | b'"' | b'*'));
    if !needs_quoting {
        out.extend_from_slice(arg);
        return;
    }
    out.push(b'"');
    for &b in arg {
        match b {
            b'"' => out.extend_from_slice(b"*\""),
            b'*' => out.extend_from_slice(b"**"),
            b'\n' => out.extend_from_slice(b"*n"),
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

/// The command-line buffer a program started with `args` gets: each one
/// quoted if it needs it ([`quote_arg_bytes`]), joined with spaces,
/// with one more space after the last and a newline -- see
/// [`Runtime::new`]'s doc. Exactly what [`StartConfig::args`] produces,
/// for a caller that has the arguments as bytes and passes the result as
/// [`StartConfig::raw_command_line`].
pub fn command_line<A: AsRef<[u8]>>(args: &[A]) -> Vec<u8> {
    let mut line = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            line.push(b' ');
        }
        quote_arg_bytes(arg.as_ref(), &mut line);
    }
    end_command_line(line)
}

/// Ends a command-line buffer that holds the arguments: with a space, if
/// there are any, and a newline -- see [`Runtime::new`]'s doc.
pub(crate) fn end_command_line(mut line: Vec<u8>) -> Vec<u8> {
    if !line.is_empty() {
        line.push(b' ');
    }
    line.push(b'\n');
    line
}

/// The shared tail of every task switch (issue #237): commits the
/// switch in `tasks`, restores `snapshot` into `cpu`, updates guest
/// `ExecBase->ThisTask`, retargets the sanitizer's tracked stack
/// region, and -- the one step deferred past the register restore --
/// runs the *incoming* task's `tc_Launch` if it asked for one
/// (`TF_LAUNCH` in `tc_Flags`), through [`ContinuationStack::
/// trampoline_now`] exactly the way [`Runtime::apply_pending_task_switch`]
/// already uses it for the outgoing task's `tc_Switch`. `tc_Launch`'s own
/// continuation re-[`crate::cpu::restore`]s `snapshot` in full once
/// `tc_Launch` itself returns -- not just `pc` -- because `tc_Launch` is
/// an ordinary subroutine call (`jsr`/`rts`) under the normal 68k ABI,
/// free to clobber `D0`/`D1`/`A0`/`A1` as scratch; the task's real resume
/// state is this snapshot (taken before `tc_Launch` ran), not whatever
/// happens to be live in the registers once it's done. `A7` ends up
/// identical either way (the trampoline's own push/pop around the call
/// nets to zero), but restoring the rest matters -- e.g. a task resuming
/// inside `Wait` needs `D0` back to its own signal mask, not `tc_Launch`'s
/// scratch leftovers.
///
/// A free function, not a method on [`Runtime`] or [`HandlerContext`],
/// specifically so it's callable from both of this function's two real
/// callers: `apply_pending_task_switch` itself (no `tc_Switch` to wait
/// for, so this runs immediately with `Runtime`'s own fields) and the
/// continuation that same method hands to `trampoline_now` when there
/// *is* one (`tc_Switch` has just returned, and all that continuation
/// gets is a `HandlerContext`, not a `Runtime`) -- both expose the same
/// four pieces this needs (`cpu`/`mem`/`tasks`/`continuations`), just
/// through different owning types.
fn commit_task_switch<C: Cpu + 'static>(
    cpu: &mut C,
    mem: &mut C::Memory,
    tasks: &mut TaskScheduler,
    continuations: &mut ContinuationStack<C>,
    dos: &mut DosState,
    // `(next task, its snapshot, its stack bounds)` -- exactly what
    // `TaskScheduler::take_pending_restore` returns, bundled into one
    // parameter (rather than four) so callers pass it straight through.
    pending: (u32, crate::cpu::RegisterSnapshot, u32, u32),
) {
    let (next, snapshot, sp_lower, sp_upper) = pending;
    // The outgoing task's per-process DOS state is parked, or dropped if
    // it has exited (see `crate::dosproc`). This must stay *before*
    // `tasks.commit`, which clears the scheduler's `exiting` flag: after
    // it an exited task would be parked and its state reused if the
    // address were ever handed out again.
    dos.switch_process(tasks.current(), tasks.is_exiting(), next);
    tasks.commit(next);
    crate::cpu::restore(cpu, &snapshot);
    mem.write_u32(EXEC_LIBRARY_BASE + EXEC_BASE_THISTASK_OFFSET, next);
    count_dispatch(mem);
    sync_nest_counts(mem, &mut *tasks);
    if let Some(shadow) = mem.shadow_mut() {
        shadow.reset_stack_tracking(sp_lower, sp_upper, snapshot.a[7]);
    }

    let incoming_flags = mem.read_u8(next + exectask::TC_FLAGS);
    if incoming_flags & exectask::TF_LAUNCH != 0 {
        let tc_launch = mem.read_u32(next + exectask::TC_LAUNCH_OFFSET);
        if tc_launch != 0 {
            // Called the way exec's dispatcher calls it, not as a
            // subroutine (issue #615): see `crate::execlaunch`. Guarded
            // like `tc_Switch`'s trampoline below (see
            // `TaskScheduler::switch_hook_active`'s doc), until the
            // context is restored.
            continuations.set_owner(next);
            crate::execlaunch::enter_tc_launch(cpu, mem, tasks, next, &snapshot, tc_launch);
        }
    }
}

impl<C: Cpu + 'static> Runtime<C> {
    /// Builds a runtime around an already-constructed CPU and loaded
    /// guest memory, per `config` (see [`StartConfig`]).
    ///
    /// The fake `dos.library` (`PutStr`) and `exec.library`
    /// (`OpenLibrary`/`OldOpenLibrary`/`CloseLibrary`) jump tables are
    /// registered automatically; see [`Runtime::library_table_mut`] to
    /// register additional handlers before calling [`Runtime::run`].
    ///
    /// # Guest command-line convention
    ///
    /// `config.args` is joined with single spaces, plus one more
    /// trailing space when there's at least one argument, then a `'\n'`
    /// (the AmigaOS CLI command-line buffer convention, confirmed
    /// against real Kickstart 3.1 hardware in issue #63: a program that
    /// parses its own arguments out of `A0`/`D0`, e.g. via `ReadArgs`,
    /// expects exactly this framing -- `"foo bar baz \n"`, not `"foo bar
    /// baz\n"`; a bare, no-argument line is still just `"\n"`) into a
    /// buffer allocated on the guest heap, with one extra `NUL` byte
    /// written after the `'\n'` as a defensive terminator for anything
    /// that scans for one instead of trusting the length. `A0` is set to
    /// that buffer's address; `D0` is set to the buffer's length
    /// *including* the `'\n'` but *not* the extra `NUL`, matching the
    /// real convention.
    pub fn new(mut cpu: C, mut mem: C::Memory, config: StartConfig) -> Self {
        // Prefill the reserved jump-table region (excluding the real
        // exception vector table at the very bottom -- see
        // EXEC_LIBRARY_BASE's "Reserved-region memory map" doc) with the
        // "unknown call" sentinel opcode before registering anything
        // real, so any `jsr`/`jmp` into an LVO nobody's registered a
        // handler for still traps cleanly (as an `UnknownCall`) instead
        // of falling through to whatever raw (zeroed) bytes happen to
        // sit there.
        let mut addr = TRAP_TABLE_BASE;
        while addr < TRAP_TABLE_END {
            mem.write_u16(addr, 0xA000 | UNKNOWN_SLOT);
            addr = addr.wrapping_add(2);
        }

        let mut table = LibraryTable::new();
        // The host devices (crate::execio's registry): each device's module
        // adds its own below, exec's device calls dispatch through it.
        let mut devices = crate::execio::DeviceRegistry::new();

        // dos.library file I/O (T10): Open/Close/Read/Write/Seek,
        // Input/Output, IoErr/SetIoErr, and PutStr (reimplemented on top
        // of Output() -- see crate::dosfile's module docs). Registered
        // unconditionally, by name through the T7 DOS_LVOS table; these
        // handlers work even before a Vfs is installed (see
        // Runtime::set_vfs) for everything except path-based calls.
        crate::dosfile::register_dos_handlers(&mut table, &mut mem);

        // dos.library locks + Examine/ExNext (T11): Lock/UnLock/DupLock/
        // ParentDir/CurrentDir and directory traversal -- see
        // crate::doslock's module docs. Same by-name registration and
        // no-Vfs-required posture as register_dos_handlers above.
        crate::doslock::register_lock_handlers(&mut table, &mut mem);

        // dos.library ExAll/ExAllEnd (the batched directory scanner
        // libnix's readdir() is built on) -- see crate::dosexall's
        // module docs. Same posture as register_lock_handlers above.
        crate::dosexall::register_dosexall_handlers(&mut table, &mut mem);

        // dos.library LoadSeg/UnLoadSeg + System()/Execute (Phase 3 stage
        // 7): real BPTR seglist loading into guest memory, and a
        // host-runner-hook-based System()/Execute -- see
        // crate::dosseg's module docs. Same by-name registration and
        // no-Vfs-required posture (fails cleanly without one) as the
        // other dos.library registrations above.
        crate::dosseg::register_dosseg_handlers(&mut table, &mut mem);

        // dos.library ReadArgs/FreeArgs (the standard template-based
        // argument parser every real Workbench/`C:` command uses) -- see
        // crate::dosargs's module docs. Same by-name registration
        // posture as the other dos.library registrations above; unlike
        // them this one does need Runtime::new's own state (the command-
        // line buffer, set on `dos` just below), not a Vfs.
        crate::dosargs::register_dosargs_handlers(&mut table, &mut mem);

        // dos.library AssignLock -- see crate::dosassign's module docs.
        crate::dosassign::register_dosassign_handlers(&mut table, &mut mem);

        // dos.library ParsePattern(NoCase)/MatchPattern(NoCase) (the
        // wildcard engine `List`/`Copy`/`Delete`/`Dir` rely on) -- see
        // crate::dospattern's module docs.
        crate::dospattern::register_dospattern_handlers(&mut table, &mut mem);

        // dos.library MatchFirst/MatchNext/MatchEnd (the AnchorPath-based
        // directory scanner built on the pattern engine above) -- see
        // crate::dosanchor's module docs.
        crate::dosanchor::register_dosanchor_handlers(&mut table, &mut mem);

        // dos.library buffered I/O (FGetC/FPutC/UnGetC/FRead/FWrite/
        // FGets/FPuts/WriteChars/Flush/SetVBuf) -- see crate::dosbuf's
        // module docs for why these need no real internal buffer.
        crate::dosbuf::register_dosbuf_handlers(&mut table, &mut mem);

        // dos.library Fault/PrintFault (secondary-error-code -> message
        // text, and printing it) -- see crate::dosfault's module docs.
        crate::dosfault::register_dosfault_handlers(&mut table, &mut mem);

        // dos.library DateStamp/Delay/CompareDates (current date/time
        // as a DateStamp, process delay, DateStamp comparison) -- see
        // crate::dosdate's module docs.
        crate::dosdate::register_dosdate_handlers(&mut table, &mut mem);

        // dos.library DateToStr (DateStamp -> human-readable strings) --
        // see crate::dosdatestr's module docs.
        crate::dosdatestr::register_dosdatestr_handlers(&mut table, &mut mem);

        // dos.library GetDeviceProc/FreeDeviceProc -- see
        // crate::dosdevproc's module docs.
        crate::dosdevproc::register_dosdevproc_handlers(&mut table, &mut mem);

        // dos.library LockDosList/NextDosEntry/UnLockDosList -- see
        // crate::dosdevlist's module docs.
        crate::dosdevlist::register_dosdevlist_handlers(&mut table, &mut mem);

        // dos.library DoPkt -- see crate::dospkt's module docs.
        crate::dospkt::register_dospkt_handlers(&mut table, &mut mem);
        crate::doscli::register_cli_handlers(&mut table, &mut mem);
        crate::dosresident::register_resident_handlers(&mut table, &mut mem);

        // dos.library AddPart/FilePart/PathPart (pure path-string
        // helpers) -- see crate::dospath's module docs.
        crate::dospath::register_dospath_handlers(&mut table, &mut mem);

        // dos.library IsFileSystem -- see crate::dosfs's module docs.
        crate::dosfs::register_dosfs_handlers(&mut table, &mut mem);
        crate::dosvolctl::register_dosvolctl_handlers(&mut table, &mut mem);

        // dos.library SetProtection -- see crate::dosprotect's module
        // docs.
        crate::dosprotect::register_dosprotect_handlers(&mut table, &mut mem);

        // dos.library SetComment -- see crate::dosnote's module docs.
        crate::dosnote::register_dosnote_handlers(&mut table, &mut mem);
        // dos.library SetOwner -- see crate::dosowner's module docs.
        crate::dosowner::register_dosowner_handlers(&mut table, &mut mem);

        // dos.library SetFileDate -- see crate::dossetfiledate's module
        // docs.
        crate::dossetfiledate::register_dossetfiledate_handlers(&mut table, &mut mem);

        // dos.library StrToLong (decimal string -> LONG) -- see
        // crate::dosstr's module docs.
        crate::dosstr::register_dosstr_handlers(&mut table, &mut mem);

        // dos.library SetVar/GetVar/DeleteVar (local shell variables
        // only -- see crate::dosvar's module docs for scope).
        crate::dosvar::register_dosvar_handlers(&mut table, &mut mem);

        // dos.library StartNotify/EndNotify (accept-and-forget stubs) --
        // see crate::dosnotify's module docs.
        crate::dosnotify::register_dosnotify_handlers(&mut table, &mut mem);

        // exec.library: only the three LVOs T12 needs (OpenLibrary /
        // OldOpenLibrary / CloseLibrary) -- see EXEC_LIBRARY_BASE's doc
        // for the full reserved-region memory map. Looked up by name
        // through the generated EXEC_LVOS table (T7-style), same as
        // dos.library, so unknown-call diagnostics on this base resolve
        // to real function names too.
        table
            .register_by_name(
                &mut mem,
                EXEC_LIBRARY_BASE,
                crate::lvos::exec::EXEC_LVOS,
                "exec.library",
                "OpenLibrary",
                open_library_handler::<C>,
            )
            .expect("OpenLibrary is in EXEC_LVOS");
        table
            .register_by_name(
                &mut mem,
                EXEC_LIBRARY_BASE,
                crate::lvos::exec::EXEC_LVOS,
                "exec.library",
                "OldOpenLibrary",
                old_open_library_handler::<C>,
            )
            .expect("OldOpenLibrary is in EXEC_LVOS");
        table
            .register_by_name(
                &mut mem,
                EXEC_LIBRARY_BASE,
                crate::lvos::exec::EXEC_LVOS,
                "exec.library",
                "TaggedOpenLibrary",
                tagged_open_library_handler::<C>,
            )
            .expect("TaggedOpenLibrary is in EXEC_LVOS");
        table
            .register_by_name(
                &mut mem,
                EXEC_LIBRARY_BASE,
                crate::lvos::exec::EXEC_LVOS,
                "exec.library",
                "CloseLibrary",
                close_library_handler::<C>,
            )
            .expect("CloseLibrary is in EXEC_LVOS");

        // exec.library memory allocation (T16): AllocMem/FreeMem/
        // AvailMem/AllocVec/FreeVec over this same GuestHeap -- see
        // crate::execmem's module docs for the flat-allocator design.
        crate::execmem::register_execmem_handlers(&mut table, &mut mem);

        // exec.library SignalSemaphore API (InitSemaphore/
        // ObtainSemaphore/ReleaseSemaphore/AttemptSemaphore) -- see
        // crate::execsem's module docs for why this single-tasking
        // runtime never needs the real waiter-queue machinery.
        crate::execsem::register_execsem_handlers(&mut table, &mut mem);

        // exec.library interrupt calls: loud SetIntVector/AddIntServer/
        // RemIntServer stubs and a real software-interrupt Cause() -- see
        // crate::execint's module docs.
        crate::execint::register_execint_handlers(&mut table, &mut mem);

        // exec.library SetFunction (jump-table patching) -- see
        // crate::execsetfunc's module docs.
        crate::execsetfunc::register_execsetfunc_handlers(&mut table, &mut mem);

        // exec.library's raw Allocate/Deallocate (a real, coalescing
        // MemHeader/MemChunk free-list allocator, deliberately separate
        // from execmem.rs's flat AllocMem/FreeMem model) -- see
        // crate::execchunk's module docs.
        crate::execchunk::register_execchunk_handlers(&mut table, &mut mem);

        // exec.library RawDoFmt (the printf-like formatter every AmigaOS
        // C startup library's own sprintf/Printf builds on) -- see
        // crate::execfmt's module docs, including how it steps the CPU
        // itself mid-handler to call back into the guest's PutChProc.
        crate::execfmt::register_execfmt_handlers(&mut table, &mut mem);

        // dos.library VPrintf/VFPrintf -- see crate::dosprintf's module
        // docs; built on execfmt's render_format core.
        crate::dosprintf::register_dosprintf_handlers(&mut table, &mut mem);

        // utility.library (T17): tag-list helpers, case-insensitive
        // string compare, character case conversion, and date helpers --
        // see crate::utility's module docs.
        crate::utility::register_utility_handlers(&mut table, &mut mem);

        // mathtrans.library/mathieeedoubbas.library/mathieeedoubtrans.
        // library: real math library implementations, not just fake
        // traps -- see crate::mathlibs's module docs.
        crate::mathlibs::register_mathlibs_handlers(&mut table, &mut mem);

        // locale.library: character classification/case-conversion/
        // string-compare + a minimal OpenLocale/CloseLocale -- see
        // crate::locale's module docs for why every function ignores
        // its `locale` argument (no real locale/catalog system).
        crate::locale::register_locale_handlers(&mut table, &mut mem);

        // intuition.library: a thin stub (DisplayAlert/AutoRequest/
        // EasyRequestArgs/CurrentTime only, no real windowing) -- see
        // crate::intuition's module docs.
        crate::intuition::register_intuition_handlers(&mut table, &mut mem);

        // graphics.library: OpenFont/CloseFont only, and only for the
        // built-in topaz.font at 8pt -- see crate::graphics's module
        // docs.
        crate::graphics::register_graphics_handlers(&mut table, &mut mem);

        // battclock.resource's three vectors (ResetBattClock/
        // ReadBattClock/WriteBattClock) -- see crate::battclock's
        // module docs. The resource node itself is installed further
        // down, once ExecBase's ResourceList header exists.
        crate::battclock::register_battclock_handlers(&mut table, &mut mem);

        // expansion.library: the autoconfig enumeration and bookkeeping
        // calls, answering truthfully that there are no boards -- see
        // crate::expansion's module docs for what is deliberately left
        // unimplemented (anything that configures hardware or mounts a
        // filesystem).
        crate::expansion::register_expansion_handlers(&mut table, &mut mem);

        // icon.library: the calls answerable without the .info disk
        // format (a missing icon, tool-type parsing, BumpRevision) --
        // see crate::icon's module docs for what still fails loudly.
        crate::icon::register_icon_handlers(&mut table, &mut mem);
        crate::audio::register_audio_handlers(&mut table, &mut mem);
        // keymap.library first: console.device's RawKeyConvert shares its
        // default-keymap state.
        let keymap = crate::keymap::register_keymap_handlers(&mut table, &mut mem);
        crate::console::register_console_handlers(&mut table, &mut mem, &mut devices, keymap);
        crate::scsidev::register_scsi_handlers(&mut table, &mut mem, &mut devices);

        // exec.library list/node primitives and single-threaded message
        // ports (Phase 3 stage 4): AddHead/AddTail/Remove/RemHead/
        // RemTail/Insert/Enqueue/FindName and CreateMsgPort/
        // DeleteMsgPort/PutMsg/GetMsg/ReplyMsg/AddPort/RemPort/FindPort
        // (a real public port list) -- see crate::execlist's module docs.
        crate::execlist::register_execlist_handlers(&mut table, &mut mem);

        // exec.library library-construction primitives a hand-rolled
        // (non-AUTOINIT) library init routine needs: MakeLibrary/
        // MakeFunctions/InitStruct/AddLibrary -- see crate::execlib.
        crate::execlib::register_execlib_handlers(&mut table, &mut mem);

        // exec.library task/signal basics + dos.library CheckSignal
        // (Phase 3 stage 5): FindTask/SetSignal/SetExcept/Wait/Signal/
        // AllocSignal/FreeSignal and CheckSignal -- see
        // crate::exectask's module docs. The fake current task struct
        // itself is created further down, once the heap exists.
        exectask::register_exectask_handlers(&mut table, &mut mem, &mut devices);

        // exec.library's device I/O: OpenDevice/CloseDevice/DoIO/SendIO/
        // WaitIO/CheckIO/AbortIO, dispatching to `devices` -- see
        // crate::execio's module docs.
        crate::execio::register_execio_handlers(&mut table, &mut mem);

        // The shared fake-library-vector handler: bound once, to a slot
        // number every auto-created fake library's jump table reuses
        // (see FAKE_LIB_SLOT's docs). No opcode word is written here --
        // open_library_handler writes them, per fake library, on demand.
        table.register_fixed_slot(FAKE_LIB_SLOT, fake_lib_vector_handler::<C>);

        // The trampoline primitive's continuation stub (L2): bound once,
        // to CONTINUATION_STUB_ADDR -- see ContinuationStack's module
        // docs for the full mechanism. Unlike FAKE_LIB_SLOT above, there
        // is only ever one such address (not one per fake library), so
        // its opcode word is written directly here rather than by
        // another handler on demand.
        table.register_fixed_slot(CONTINUATION_SLOT, continuation_stub_handler::<C>);
        mem.write_u16(CONTINUATION_STUB_ADDR, 0xA000 | CONTINUATION_SLOT);

        // The task-exit stub (issue #121): bound once, to
        // TASK_EXIT_STUB_ADDR -- see crate::taskswitch's module docs.
        // Like CONTINUATION_SLOT above, there is only ever one such
        // address, shared by every CreateNewProc child task's initial
        // stack.
        table.register_fixed_slot(TASK_EXIT_SLOT, exectask::task_exit_stub_handler::<C>);
        mem.write_u16(TASK_EXIT_STUB_ADDR, 0xA000 | TASK_EXIT_SLOT);

        // tc_Launch as exec's dispatcher calls it (issue #615): the stub
        // the hook returns to, and `ex_LaunchPoint` -- whose address
        // ExecBase +560 holds, where ixemul's launch_glue reads it.
        table.register_fixed_slot(
            LAUNCH_RETURN_SLOT,
            crate::execlaunch::launch_return_stub_handler::<C>,
        );
        mem.write_u16(LAUNCH_RETURN_STUB_ADDR, 0xA000 | LAUNCH_RETURN_SLOT);
        table.register_fixed_slot(
            LAUNCH_POINT_SLOT,
            crate::execlaunch::launch_point_stub_handler::<C>,
        );
        mem.write_u16(LAUNCH_POINT_STUB_ADDR, 0xA000 | LAUNCH_POINT_SLOT);
        mem.write_u32(
            EXEC_LIBRARY_BASE + crate::execlaunch::EXEC_BASE_LAUNCHPOINT_OFFSET,
            LAUNCH_POINT_STUB_ADDR,
        );

        // AbsExecBase: guest address 4 holds EXEC_LIBRARY_BASE, the
        // pointer real startup code reads via `move.l 4,a6`. Written
        // after the sentinel prefill above so it isn't overwritten by
        // it (this is a plain data word, never a jump-table entry).
        mem.write_u32(ABS_EXEC_BASE_ADDR, EXEC_LIBRARY_BASE);

        // struct Library headers (see write_library_node's doc) for the
        // four real library bases -- a guest that reads
        // lib_Version/lib_Revision directly (as e.g. the real Version
        // command does to report Kickstart/Workbench numbers, off
        // version.library rather than exec.library -- see
        // VERSION_LIBRARY_BASE's doc) gets a real-looking answer instead
        // of whatever the sentinel prefill above left there.
        write_library_node(&mut mem, DOS_LIBRARY_BASE);
        write_library_node(&mut mem, EXEC_LIBRARY_BASE);
        write_library_node(&mut mem, UTILITY_LIBRARY_BASE);
        write_library_node(&mut mem, VERSION_LIBRARY_BASE);
        write_library_node(&mut mem, MATHTRANS_LIBRARY_BASE);
        write_library_node(&mut mem, MATHIEEEDOUBBAS_LIBRARY_BASE);
        write_library_node(&mut mem, MATHIEEEDOUBTRANS_LIBRARY_BASE);
        write_library_node(&mut mem, MATHIEEESINGBAS_LIBRARY_BASE);
        write_library_node(&mut mem, MATHIEEESINGTRANS_LIBRARY_BASE);
        write_library_node(&mut mem, MATHFFP_LIBRARY_BASE);
        write_library_node(&mut mem, LOCALE_LIBRARY_BASE);
        write_library_node(&mut mem, INTUITION_LIBRARY_BASE);
        write_library_node(&mut mem, GRAPHICS_LIBRARY_BASE);
        write_library_node(&mut mem, ICON_LIBRARY_BASE);
        write_library_node(&mut mem, KEYMAP_LIBRARY_BASE);
        // An AHI driver is version 4 ([`crate::audio`]).
        write_library_node(&mut mem, AHISUB_LIBRARY_BASE);
        mem.write_u16(AHISUB_LIBRARY_BASE.wrapping_add(LIB_VERSION_OFFSET), 4);
        mem.write_u16(AHISUB_LIBRARY_BASE.wrapping_add(LIB_REVISION_OFFSET), 0);
        // A device's node type is NT_DEVICE, not write_library_node's
        // NT_LIBRARY -- see TIMER_DEVICE_BASE's doc.
        for device in [TIMER_DEVICE_BASE, CONSOLE_DEVICE_BASE] {
            write_library_node(&mut mem, device);
            mem.write_u8(device.wrapping_add(LIB_NODE_TYPE_OFFSET), NT_DEVICE);
        }

        // dl_TimeReq: give dos.library a real (fake) persistent
        // timerequest whose io_Device is TIMER_DEVICE_BASE, exactly as
        // OpenDevice("timer.device") already does for guest-initiated
        // opens (see exectask::timer_open) -- see
        // DOS_DL_TIMEREQ_OFFSET's doc for why this matters.
        for addr in DOS_TIMEREQ_ADDR..(DOS_TIMEREQ_ADDR + DOS_TIMEREQ_SIZE) {
            mem.write_u8(addr, 0);
        }
        mem.write_u32(
            DOS_TIMEREQ_ADDR + DOS_TIMEREQ_IO_DEVICE_OFFSET,
            TIMER_DEVICE_BASE,
        );
        // Marked replied, as OpenDevice leaves a fresh request, so
        // `CheckIO` reports it done rather than in progress forever.
        mem.write_u8(
            DOS_TIMEREQ_ADDR + crate::execlist::LN_TYPE,
            crate::execlist::NT_REPLYMSG,
        );
        mem.write_u32(DOS_LIBRARY_BASE + DOS_DL_TIMEREQ_OFFSET, DOS_TIMEREQ_ADDR);

        // Real struct ExecBase (NDK exec/execbase.h) extends well past
        // struct Library -- SoftVer, ChkBase, the Capture vectors,
        // MemList/ResourceList/DeviceList/IntrList, etc. -- all the way
        // out to SemaphoreList at EXEC_BASE_SEMAPHORELIST_OFFSET (past
        // LibList at EXEC_BASE_LIBLIST_OFFSET). This runtime doesn't
        // populate most of those with real values, but real guest code
        // (real Version included -- see the module-level empirical-
        // corpus notes in docs/plan.md) can and does read them. Zero
        // the whole span so an unpopulated field reads as a clean,
        // unsurprising `0` rather than the sentinel prefill's `0xA000`
        // trap opcode pattern -- EXEC_BASE_SOFTVER_OFFSET below,
        // write_library_list_nodes' LibList, and SemaphoreList's own
        // init_list_header call all then overwrite their own portion
        // of this same span with real data.
        for addr in (EXEC_LIBRARY_BASE + LIB_STRUCT_SIZE)
            ..(EXEC_LIBRARY_BASE + EXEC_BASE_SEMAPHORELIST_OFFSET)
        {
            mem.write_u8(addr, 0);
        }
        mem.write_u16(
            EXEC_LIBRARY_BASE + EXEC_BASE_SOFTVER_OFFSET,
            LIBRARY_REVISION,
        );
        mem.write_u16(
            EXEC_LIBRARY_BASE + EXEC_BASE_ATTNFLAGS_OFFSET,
            config.attn_flags,
        );
        mem.write_u16(
            EXEC_LIBRARY_BASE + EXEC_BASE_TASKTRAPALLOC_OFFSET,
            exectask::TRAP_SYSTEM_RESERVED,
        );
        // A PAL machine: 50 Hz vertical/mains, 709379 Hz E clock --
        // the same rate ReadEClock() reports (ECLOCK_PAL_HZ).
        mem.write_u8(EXEC_LIBRARY_BASE + EXEC_BASE_VBLANKFREQUENCY_OFFSET, 50);
        mem.write_u8(EXEC_LIBRARY_BASE + EXEC_BASE_VBLANKFREQUENCY_OFFSET + 1, 50);
        mem.write_u32(
            EXEC_LIBRARY_BASE + EXEC_BASE_ECLOCKFREQUENCY_OFFSET,
            crate::exectask::ECLOCK_PAL_HZ,
        );
        mem.write_u32(CACHE_BITS_ADDR, CACHE_BITS_DEFAULT);
        write_library_list_nodes(&mut mem);
        crate::execlist::init_list_header(&mut mem, EXEC_LIBRARY_BASE + EXEC_BASE_PORTLIST_OFFSET);
        crate::execlist::init_list_header(&mut mem, EXEC_LIBRARY_BASE + EXEC_BASE_TASKREADY_OFFSET);
        crate::execlist::init_list_header(&mut mem, EXEC_LIBRARY_BASE + EXEC_BASE_TASKWAIT_OFFSET);
        crate::execlist::init_list_header(
            &mut mem,
            EXEC_LIBRARY_BASE + EXEC_BASE_RESOURCELIST_OFFSET,
        );
        // battclock.resource, on the resource list just initialized
        // (issue #278): the one system resource this runtime can
        // provide without emulating any hardware, since it is a clock
        // and volamos already has one. See crate::battclock's module
        // docs -- including why the gcc/libstubs startup code makes
        // this the difference between a program running and dying
        // before main().
        // scsi.device, on the device list, with no units until a `-D`
        // gives it some (issue #461): a driver whose controller has
        // nothing attached, not a missing driver.
        crate::execlist::init_list_header(
            &mut mem,
            EXEC_LIBRARY_BASE + EXEC_BASE_DEVICELIST_OFFSET,
        );
        crate::scsidev::install_scsi_device(
            &mut mem,
            EXEC_LIBRARY_BASE + EXEC_BASE_DEVICELIST_OFFSET,
        );
        crate::battclock::install_battclock_resource(&mut mem);
        // expansion.library's struct ExpansionBase: a real header and
        // two well-formed empty lists (boards, mounts). See
        // crate::expansion's module docs -- "nothing is plugged in" is
        // the true answer here, and a guest has to be able to ask.
        crate::expansion::install_expansion_base(&mut mem);
        crate::execlist::init_list_header(
            &mut mem,
            EXEC_LIBRARY_BASE + EXEC_BASE_SEMAPHORELIST_OFFSET,
        );
        // The " SetPatch " marker semaphore a real system has by the time
        // any program runs (mmu.library refuses to start without it);
        // see execsem::install_setpatch_semaphore.
        crate::execsem::install_setpatch_semaphore(&mut mem);

        let mut registry = LibraryRegistry::new();
        registry.register_real("dos.library", DOS_LIBRARY_BASE);
        registry.register_real("exec.library", EXEC_LIBRARY_BASE);
        registry.register_real("utility.library", UTILITY_LIBRARY_BASE);
        registry.register_real("version.library", VERSION_LIBRARY_BASE);
        registry.register_real("mathtrans.library", MATHTRANS_LIBRARY_BASE);
        registry.register_real("mathieeedoubbas.library", MATHIEEEDOUBBAS_LIBRARY_BASE);
        registry.register_real("mathieeedoubtrans.library", MATHIEEEDOUBTRANS_LIBRARY_BASE);
        registry.register_real("mathieeesingbas.library", MATHIEEESINGBAS_LIBRARY_BASE);
        registry.register_real("mathieeesingtrans.library", MATHIEEESINGTRANS_LIBRARY_BASE);
        registry.register_real("mathffp.library", MATHFFP_LIBRARY_BASE);
        registry.register_real("locale.library", LOCALE_LIBRARY_BASE);
        registry.register_real("intuition.library", INTUITION_LIBRARY_BASE);
        registry.register_real("graphics.library", GRAPHICS_LIBRARY_BASE);
        registry.register_real("expansion.library", EXPANSION_LIBRARY_BASE);
        registry.register_real("icon.library", ICON_LIBRARY_BASE);
        registry.register_real("keymap.library", KEYMAP_LIBRARY_BASE);

        // Exit sentinel: any A-line word works (we never decode it; the
        // exit path is short-circuited on address, not opcode), but using
        // a real slot number keeps the trap table self-consistent to
        // read/disassemble.
        mem.write_u16(EXIT_STUB_ADDR, 0xA000 | EXIT_SLOT);

        // Stack: a region (see `StartConfig::stack_size`, clamped to at
        // least `guestmem::MIN_STACK_SIZE`) at the top of guest memory,
        // 4-byte aligned, carrying the three-longword entry frame real
        // AmigaOS hands a CLI command (see below), with the exit
        // sentinel as the return address for the program's outermost
        // `rts`.
        let stack_size = config.stack_size.max(MIN_STACK_SIZE);
        let top = (mem.len() as u32) & !3;

        // Heap: from the loaded program's end (rounded up) to the base
        // of the reserved stack region, so it never overlaps either.
        let stack_base = top.saturating_sub(stack_size) & !3;
        let layout = config
            .memory_layout
            .clone()
            .unwrap_or_else(|| crate::memmap::MemoryLayout::legacy_exact(mem.len() as u32));
        // The heap spans every region of the layout above the loaded
        // program (a layout can have RAM beyond the primary segment the
        // stack lives in), minus the stack region itself.
        let mut heap = GuestHeap::with_layout(layout, config.load_end, u32::MAX);
        heap.reserve_overlapping(stack_base, top);
        // ExecBase.MemList: one MemHeader per region, so memory-
        // enumerating programs see RAM (issue #318); MaxLocMem is the
        // chip size, as on a real machine.
        heap.install_memlist(
            &mut mem,
            EXEC_LIBRARY_BASE + EXEC_BASE_MEMLIST_OFFSET,
            CHIP_MEMHEADER_ADDR,
        );
        heap.sync_memlist(&mut mem);
        let chip_size = heap
            .capacity_matching(crate::execmem::MEMF_CHIP)
            .unwrap_or(0);
        mem.write_u32(
            EXEC_LIBRARY_BASE + EXEC_BASE_MAXLOCMEM_OFFSET,
            chip_size.min(u64::from(u32::MAX)) as u32,
        );
        // ExecBase.ResModules: an empty, terminated array rather than NULL,
        // so a program walking it (C:Version does) ends cleanly.
        mem.write_u32(RESMODULES_ARRAY_ADDR, 0);
        mem.write_u32(
            EXEC_LIBRARY_BASE + EXEC_BASE_RESMODULES_OFFSET,
            RESMODULES_ARRAY_ADDR,
        );
        // Exec's trap handling: the vectors, their entry stubs and
        // ExecBase.TaskTrapCode.
        install_trap_vectors(&mut mem);

        // The entry stack frame, in real AmigaOS's `RunCommand`
        // layout (issues #178 and #279) -- ascending addresses:
        //
        //   top - 12  [return address]  <- initial sp
        //   top -  8  [stack size]      <- pr_ReturnAddr
        //   top -  4  [caller's stack pointer]
        //
        // i.e. the stack size sits *above* the return address the
        // program's outermost `rts` lands on, and the initial `sp` is
        // `pr_ReturnAddr - 4`. That ordering is load-bearing: vbcc's
        // resident startup (`minres.o`) saves its data block at entry
        // `sp - 4` and reads it back at `pr_ReturnAddr - 8` on exit,
        // and `_geta4` finds the same block the same way, so a frame
        // built the other way round makes it `FreeMem` whatever
        // happened to be 8 bytes lower (issue #279). AROS's m68k
        // `AOS_CallEntry` (`arch/m68k-all/dos/callentry.S`) builds
        // exactly this: `move.l %a5,%sp@-` pushes the stack size,
        // `move.l %sp,%a3@` stores that address into `pr_ReturnAddr`,
        // and the following `jsr (%a4)` pushes the return address one
        // longword below it.
        //
        // The top slot is the caller's stack pointer on real AmigaOS
        // (the shell's own `SP`, which `RunCommand` restores from);
        // this runtime has no guest-side caller -- the outermost `rts`
        // lands on `EXIT_STUB_ADDR` and `Runtime::run` ends the
        // program in host code -- so it stays `0`. It exists so
        // `pr_ReturnAddr + 8` is the stack region's upper bound, the
        // derivation `ixemul.library`'s startup uses (issue #178);
        // see exectask::PR_RETURNADDR_OFFSET's doc for that side.
        mem.write_u32(top.wrapping_sub(4), 0);
        let return_addr_footer = top.wrapping_sub(8);
        mem.write_u32(return_addr_footer, return_addr_footer - stack_base);
        let sp = return_addr_footer.wrapping_sub(4);
        mem.write_u32(sp, EXIT_STUB_ADDR);

        // dos.library state, created here (rather than at this
        // function's end, where it used to live) so its Input() handle
        // can be eagerly allocated below and threaded into the fake
        // CLI struct's cli_StandardInput -- see
        // exectask::CLI_STANDARD_INPUT_OFFSET's doc.
        let mut dos = DosState::new(None);

        // Input() handle: allocated eagerly (rather than on first
        // guest Input() call, dos.library's normal lazy-allocation
        // path) so cli_StandardInput can be populated below with the
        // same address a later Input() call will return, matching
        // real AmigaOS where a CLI's standard input already exists at
        // process-creation time.
        let input_addr = dos
            .input_addr(&mut heap, &mut mem)
            .expect("guest heap has room for the eagerly allocated Input() handle");
        // Output() is allocated just as eagerly, so the task's pr_COS can
        // point at it from the start.
        let output_addr = dos
            .output_addr(&mut heap, &mut mem)
            .expect("guest heap has room for the eagerly allocated Output() handle");

        // Fake current task (Phase 3 stage 5; stack bounds since stage
        // 6): a real, guest-visible struct Task allocated on the heap
        // just created above, before anything else claims heap space.
        // tc_SPLower/tc_SPUpper are set to this run's actual stack
        // region ([stack_base, top]) so StackSwap and the stack-overflow
        // check below have real bounds to work with. See
        // crate::exectask's module docs for exactly which fields are
        // maintained.
        let task = exectask::create_current_task(
            &mut mem,
            &mut heap,
            stack_base,
            top,
            &config.program_name,
            input_addr,
            output_addr,
            return_addr_footer,
        );
        mem.write_u32(EXEC_LIBRARY_BASE + EXEC_BASE_THISTASK_OFFSET, task);
        // Outside `Forbid()` and `Disable()`, as exec starts: -1.
        mem.write_u8(EXEC_LIBRARY_BASE + EXEC_BASE_IDNESTCNT_OFFSET, 0xFF);
        mem.write_u8(EXEC_LIBRARY_BASE + EXEC_BASE_TDNESTCNT_OFFSET, 0xFF);

        // Command-line buffer: args joined with spaces, '\n'-terminated
        // (the length reported in D0 includes this '\n'), plus one extra
        // NUL byte as a defensive terminator for code that scans instead
        // of trusting D0. Allocated on the heap built just above.
        //
        // **Confirmed against real Kickstart 3.1 hardware (issue #63)**:
        // when there's at least one argument, real AmigaOS's own buffer
        // carries an extra trailing space *before* the final '\n' (e.g.
        // `"foo bar baz \n"`, not `"foo bar baz\n"`) -- as if each
        // argument were individually followed by a separator space,
        // including the last one, rather than the arguments being
        // joined by spaces and only then newline-terminated. A bare,
        // no-argument command line has no leading space either way
        // (just `"\n"`), which volamos already produced correctly.
        //
        // Each `config.args` element is re-quoted with `quote_arg_bytes`
        // before joining -- the host shell has already split argv into
        // separate elements and stripped ITS OWN quoting, so an element
        // containing whitespace (e.g. a multi-word `Filenote ... COMMENT
        // "a whole sentence"` argument) needs AmigaDOS-style quotes
        // reintroduced here, or the guest's own `ReadArgs` -- which parses
        // this buffer as raw, ReadArgs-syntax command-line text, exactly
        // like a real Shell prompt -- would see it as several separate
        // unquoted tokens instead of the one argument it actually is.
        // Found via the real Workbench 3.1.4 Filenote binary silently
        // mis-parsing a multi-word comment.
        //
        // `config.raw_command_line`, when set, bypasses all of the above
        // entirely -- see its own doc for why (RunCommand's real, documented
        // argptr/argsize-passthrough semantics).
        let line = if let Some(raw) = &config.raw_command_line {
            raw.clone()
        } else {
            command_line(&config.args)
        };
        let line_len = line.len() as u32;
        let args_addr = heap
            .alloc(&mut mem, line_len + 1)
            .expect("guest heap has room for the command-line buffer");
        {
            let mut a = args_addr;
            for &b in &line {
                mem.write_u8(a, b);
                a = a.wrapping_add(1);
            }
            mem.write_u8(a, 0);
        }

        // User mode, with a supervisor stack (issue #422): a task runs as it
        // does on a real machine, with exceptions, `Supervisor()` routines and
        // `tc_Launch` hooks on exec's one supervisor stack. The CPU starts in
        // supervisor mode; the stack pointer written there is the
        // supervisor stack's, and the one written after the switch the
        // task's own.
        let supervisor_stack = heap
            .alloc(&mut mem, SUPERVISOR_STACK_BYTES)
            .expect("the guest heap has room for the 8 KiB supervisor stack: --ram is too small");
        cpu.set_address_register(
            AddressRegister(7),
            supervisor_stack + SUPERVISOR_STACK_BYTES,
        );
        cpu.set_sr(0x0000);
        cpu.set_address_register(AddressRegister(7), sp);

        // Start below-stack-pointer tracking, if the caller installed a
        // shadow map before handing us this memory (the CLI's
        // `--sanitize` does exactly that, see `crate::memory::
        // FlatMemory::enable_sanitizer`). This is the only place that
        // knows all three of the stack region's bounds and the initial
        // SP at once, and it has to happen *after* A7 is set above:
        // everything below the starting stack pointer is dead memory,
        // and poisoning it relative to the wrong SP would either miss
        // the region entirely or poison live bytes.
        if let Some(shadow) = mem.shadow_mut() {
            shadow.begin_stack_tracking(stack_base, top, sp);
            // The pr_ReturnAddr frame written above (stack size,
            // caller's stack pointer) sits *above* this initial `sp`,
            // outside the range begin_stack_tracking just poisoned as
            // dead below-SP space, so a guest reading it through
            // pr_ReturnAddr -- as a real ixemul.library or vbcc
            // `minres.o` startup does -- needs no healing here.
            // Before issue #279 those two longwords lived below `sp`
            // and did.
        }

        cpu.set_address_register(AddressRegister(6), DOS_LIBRARY_BASE);
        cpu.set_address_register(AddressRegister(0), args_addr);
        cpu.set_data_register(DataRegister(0), line_len);
        cpu.set_pc(config.entry);

        // pr_Arguments: the same command-line buffer A0/D0 just got,
        // also reachable later via the process struct -- see
        // `exectask::PR_ARGUMENTS_OFFSET`'s doc for why a real guest
        // startup may read this instead of (or in addition to) A0/D0.
        mem.write_u32(task + exectask::PR_ARGUMENTS_OFFSET, args_addr);
        crate::execlist::init_list_header(&mut mem, task + exectask::PR_LOCALVARS_OFFSET);

        // The same text in the Input() buffer, where ReadArgs reads it,
        // as RunCommand puts it there on AmigaOS: see DosState::input_buf.
        dos.input_buf = line.clone();

        // Every built-in library has its handlers and its header by now.
        table.write_jump_table_sizes(&mut mem);

        // The run's clock, taken before `cpu` moves into the runtime.
        let run_clock = cpu.run_clock();

        Self {
            cpu,
            mem,
            table,
            heap,
            registry,
            dos,
            task,
            tasks: {
                let mut tasks = TaskScheduler::new(task);
                tasks.set_supervisor_stack(supervisor_stack);
                tasks
            },
            continuations: ContinuationStack::new(),
            bsdsocket: BsdSocketState::new(),
            intuition: crate::intuition::IntuitionState::new(),
            timers: {
                let mut timers = exectask::PendingTimers::new();
                timers.set_clock(run_clock);
                timers
            },
            devices,
            disks: crate::scsidev::ScsiDevice::new(),
            cold_reboot: false,
            quantum_end: None,
            launch_poll: None,
            launch_tick: LAUNCH_TICK,
            host_break_poll: None,
            host_break_folding: false,
            stack_report_enabled: false,
            private_stacks: HashMap::new(),
            stopped_at_breakpoint: None,
            parked_retry: None,
            stub_violation: None,
            trap_pc: 0,
            run_limits: crate::cpu::RunLimits::default(),
            stack_usage: BTreeMap::new(),
            top_seglist: 0,
            wb_message: 0,
            shell_packet: 0,
            cpu_library_cell: 0,
            cpu_library_name: None,
        }
    }

    /// Guest address of the fake "current task" struct -- see
    /// [`HandlerContext::current_task`] and [`crate::exectask`]'s module
    /// docs.
    pub fn current_task(&self) -> u32 {
        self.task
    }

    /// The cooperative scheduler's view of every task but the running one
    /// -- for tests that check what `AddTask`/`RemTask` left behind.
    #[cfg(test)]
    pub(crate) fn tasks(&self) -> &TaskScheduler {
        &self.tasks
    }

    /// Installs (or replaces) the [`Vfs`] used by `dos.library` path-based
    /// calls (`Open`, and T11's `Lock`/`Examine`/...). Without this,
    /// those calls fail cleanly with an `IoErr()` of
    /// [`crate::dosfile::ERROR_OBJECT_NOT_FOUND`] (see
    /// [`crate::dosfile`]'s module docs); `Input`/`Output`/`PutStr`/
    /// `IoErr`/`SetIoErr` work either way.
    ///
    /// Also seeds the process's `pr_CurrentDir` with a real lock on the
    /// [`Vfs`]'s initial current directory, as a Shell launch leaves it:
    /// a guest that reads the field directly (a `getcwd()` doing
    /// `NameFromLock(pr_CurrentDir)`) otherwise saw `0` -- `SYS:` -- until
    /// its first `CurrentDir`. A `SYS:` cwd stays `0`, which already
    /// means the boot volume's root, so installing a `Vfs` still doesn't
    /// create the lazily-backed `SYS:` directory on the host. A cwd that
    /// can't be locked stays `0` too; `Vfs::new` has already validated
    /// its volume, so that's only a host directory that's gone missing.
    pub fn set_vfs(&mut self, vfs: Vfs) {
        let cwd = vfs.cwd().to_string();
        self.dos.vfs = Some(vfs);
        self.dos.dev_sync_vfs();
        if cwd.eq_ignore_ascii_case("SYS:") {
            return;
        }
        let Ok(bptr) = self.dos.lock(
            &mut self.heap,
            &mut self.mem,
            &cwd,
            crate::doslock::SHARED_LOCK,
        ) else {
            return;
        };
        self.dos.current_dir_lock = Some(crate::guestmem::addr_from_bptr(bptr));
        self.mem
            .write_u32(self.task + crate::exectask::PR_CURRENT_DIR_OFFSET, bptr);
    }

    /// The host path an Amiga path (`WORK:src/x.c`, or a relative one) names
    /// under the program's volumes and assigns, if it exists. For handing
    /// a debugger the path of a source file, which it opens itself.
    pub fn host_path_for(&self, amiga_path: &str) -> Option<std::path::PathBuf> {
        self.dos
            .vfs
            .as_ref()?
            .resolve(amiga_path, ResolveMode::MustExist)
            .ok()
    }

    /// Enables the `--libs-dir` override: `OpenLibrary` checks the
    /// [`LIBS_DIR_OVERRIDE_VOLUME`] volume before this runtime's own
    /// native/fake library resolution, for every subsequent `OpenLibrary`
    /// call, but after the libraries already loaded from disk, which it
    /// opens again, and never for the libraries of
    /// [`is_built_in_only_library`] -- see [`open_library_common`]'s doc for
    /// the full tier ordering. Must be called *after* [`Self::set_vfs`]
    /// with a [`Vfs`] that already has [`LIBS_DIR_OVERRIDE_VOLUME`]
    /// mounted onto the override's host directory (a CLI's own job --
    /// `crates/volamos/src/main.rs`'s `vfs_config_from_opts` adds it
    /// onto `VfsConfig.volumes` whenever `--libs-dir` was given), or
    /// every `OpenLibrary` call simply finds nothing there and falls
    /// through to the normal resolution unchanged.
    ///
    /// Deliberately opt-in, like [`Self::enable_bsdsocket`]: swapping a
    /// native implementation for real, unvalidated 68k code is exactly
    /// the kind of thing that must never happen by default.
    pub fn enable_libs_dir_override(&mut self) {
        self.dos.libs_dir_override = true;
    }

    /// Turns audio on (issue #629): the built-in `volamos.audio` AHI
    /// driver ([`crate::audio`]) becomes `OpenLibrary`-able, with `sink` as
    /// its hardware. Off by default: without it the name is not a library.
    pub fn enable_audio(&mut self, sink: Box<dyn crate::audio::AudioSink>) {
        self.dos.audio.enable(sink);
        self.registry
            .register_real("volamos.audio", AHISUB_LIBRARY_BASE);
    }

    /// Ends the audio and returns what it did: closes the sink. Call when
    /// the run is over; audio that was never enabled gives empty stats.
    pub fn finish_audio(&mut self) -> crate::audio::AudioStats {
        self.dos.audio.finish()
    }

    /// The `bsdsocket.library` state, for tests that set up what a call
    /// reads or check what it left.
    #[cfg(test)]
    pub(crate) fn bsdsocket_state_mut(&mut self) -> &mut BsdSocketState {
        &mut self.bsdsocket
    }

    /// Registers `bsdsocket.library` as a real, `OpenLibrary`-able
    /// library on [`BSDSOCKET_LIBRARY_BASE`] -- see [`crate::bsdsocket`]'s
    /// module docs for why this isn't done unconditionally by
    /// [`Runtime::new`] (real host network access is a meaningfully
    /// different trust boundary than everything else this runtime
    /// implements by default, so it needs the same kind of explicit
    /// opt-in [`Self::set_vfs`] already requires for filesystem access --
    /// a CLI should only call this behind its own explicit flag). Without
    /// calling this, `OpenLibrary("bsdsocket.library", 0)` behaves
    /// exactly like it does for any other library this runtime doesn't
    /// implement: not found (matching a real bare KS/WB 3.1 system with
    /// no TCP/IP stack installed). `access` says whether the guest's
    /// sockets reach the host's network or only its loopback interface.
    pub fn enable_bsdsocket(&mut self, access: crate::bsdsocket::NetAccess) {
        self.bsdsocket.set_access(access);
        crate::bsdsocket::register_bsdsocket_handlers(
            &mut self.table,
            &mut self.mem,
            BSDSOCKET_LIBRARY_BASE,
        );
        write_library_node(&mut self.mem, BSDSOCKET_LIBRARY_BASE);
        self.table
            .write_jump_table_size(&mut self.mem, BSDSOCKET_LIBRARY_BASE);
        self.registry
            .register_real("bsdsocket.library", BSDSOCKET_LIBRARY_BASE);
    }

    /// Opts this runtime into folding a pending host `SIGINT`/`SIGTERM`
    /// (see [`exectask::fold_pending_host_break`]) into the guest's
    /// `SIGBREAKF_CTRL_C` on every trap dispatched by [`Self::run`].
    ///
    /// Deliberately opt-in (issue #210): [`exectask::PENDING_HOST_BREAK`]
    /// is a single process-global `static`, since the signal handler has
    /// to be able to find it from anywhere. Folding it unconditionally
    /// on every `Runtime::run` call would mean any two `Runtime`s alive
    /// at once in the same process -- notably every other test module's
    /// own short-lived `Runtime`s, run concurrently by the test runner --
    /// could clobber each other's pending flag. A real CLI invocation
    /// (`crates/volamos/src/main.rs`) should call this once, right after
    /// constructing its `Runtime`, so `Ctrl-C` actually reaches the
    /// guest; tests that don't care about host-break behavior should
    /// leave it unset.
    pub fn enable_host_break_folding(&mut self) {
        self.host_break_folding = true;
    }

    /// Opts into `--stack-report`-style tracking: from this call on,
    /// [`Self::run`]'s dispatch loop records the lowest `A7` ever seen on
    /// each distinct stack region the current task runs on, retrievable
    /// afterward via [`Self::stack_usage_report`]. Off by default --
    /// see [`Self::stack_report_enabled`]'s doc for the cost this avoids
    /// when unset.
    pub fn enable_stack_report(&mut self) {
        self.stack_report_enabled = true;
    }

    /// Stops [`Self::run`] with [`RuntimeError::LimitReached`] once
    /// `limits`' instruction budget is spent or its stop flag is raised
    /// (issue #453). The CPU checks between batches of instructions, so
    /// this also stops a guest that never makes a library call, and
    /// first thing whenever it is run again after a trap, so it stops
    /// one that sleeps in library calls between a few instructions too
    /// (in a `Delay` loop, say), where it returns from the call it was
    /// in. A guest blocked inside a host call (a console
    /// `Read`, `WaitSelect`) isn't running instructions and so isn't
    /// stopped by the flag; the caller's watchdog has to deal with that.
    pub fn set_run_limits(&mut self, limits: crate::cpu::RunLimits) {
        self.cpu.set_run_limits(limits.clone());
        self.run_limits = limits;
    }

    /// The check of `a7` against the current task's stack that
    /// [`Self::run`] makes at every dispatched call.
    ///
    /// Inside the task's own `tc_SPLower`/`tc_SPUpper` is the ordinary case.
    /// Outside, it is a stack overflow, **unless the program has moved to a
    /// stack of its own**, as many do with `exg d0,sp` after an `AllocMem`
    /// (Dreamsweeper, and others): a real exec objects to nothing of the kind
    /// (measured on Kickstart 3.1 and 3.2 in Copperline: a call, a `Forbid()`
    /// and a `Delay()` that switches the task out, all on a private stack, and
    /// no alert). So an `A7` outside the bounds but inside a live allocation
    /// of the program's, big enough to be a stack, is taken as that, and the
    /// block is the bounds until `A7` is back inside the task's own. Running
    /// off the end of the block is a stack overflow as before.
    ///
    /// This lets through a runaway recursion that overshoots into another
    /// live block between two library calls, as well as the switch, since
    /// only `A7` is seen; so a block that is the neighbour of the stack just
    /// left (the one right below it, which a descent reaches first) is not
    /// taken, and `--sanitize` still watches stack accesses.
    fn check_stack(&mut self, a7: u32) -> Result<(), DispatchError> {
        let task = self.task;
        let lower = self.mem.read_u32(task + exectask::TC_SPLOWER);
        let upper = self.mem.read_u32(task + exectask::TC_SPUPPER);
        if a7 >= lower && a7 <= upper {
            if !self.private_stacks.is_empty() {
                self.private_stacks.remove(&task);
            }
            return Ok(());
        }
        let mut current = self.private_stacks.get(&task).copied();
        if let Some((lo, hi)) = current {
            // The block has to still be there: a program that has freed it
            // while on it, or a task that is gone, leaves no stack behind.
            if self.heap.size_of_live_alloc(lo) != Some(hi - lo) {
                self.private_stacks.remove(&task);
                current = None;
            } else if a7 >= lo && a7 <= hi {
                return Ok(());
            }
        }
        // A block the program could have moved its stack to: live, big
        // enough, and not touching the stack that was just left.
        let (left_lo, left_hi) = current.unwrap_or((lower, upper));
        if lower <= upper
            && let Some((start, size)) = self.heap.live_alloc_containing(a7)
        {
            let end = start.wrapping_add(size);
            // Not the stack just left, nor anything touching it: the block
            // that holds it, or the neighbour a descent reaches first.
            let touches_left = start <= left_hi && end >= left_lo;
            if size >= PRIVATE_STACK_MIN && !touches_left {
                self.private_stacks.insert(task, (start, end));
                return Ok(());
            }
        }
        let (lower, upper) = current.unwrap_or((lower, upper));
        Err(DispatchError::StackOverflow {
            a7,
            lower,
            upper,
            private: current.is_some(),
        })
    }

    /// Updates [`Self::stack_usage`] for the stack region `task` is
    /// currently on, given its freshly-observed `a7`, `sp_lower`, and
    /// `sp_upper` (the caller already read these for
    /// `Runtime::check_stack`, so this takes them rather than
    /// re-reading guest memory itself).
    fn record_stack_usage(&mut self, task: u32, a7: u32, sp_lower: u32, sp_upper: u32) {
        let entry = self.stack_usage.entry(sp_lower).or_insert(StackUsageEntry {
            sp_lower,
            sp_upper,
            min_a7_seen: a7,
            task,
        });
        entry.sp_upper = sp_upper;
        entry.task = task;
        entry.min_a7_seen = entry.min_a7_seen.min(a7);
    }

    /// This run's per-stack-region high-water marks, sorted by `sp_lower`
    /// -- `None` unless [`Self::enable_stack_report`] was called (the
    /// same "opt-in instrumentation reports `None` when off" convention
    /// [`Self::emulated_cycles`] already uses). `Some(&[])` (as opposed
    /// to `None`) is possible for a program that made no library calls
    /// at all -- `--stack-report`'s own granularity limit, same as
    /// `Runtime::check_stack`'s.
    pub fn stack_usage_report(&self) -> Option<Vec<StackUsageEntry>> {
        if !self.stack_report_enabled {
            return None;
        }
        Some(self.stack_usage.values().copied().collect())
    }

    /// Populates `PROGDIR:` (issue #17): if `host_dir` (the launched
    /// binary's own containing directory -- a host path, since
    /// `<program>` on the CLI is resolved directly against the host
    /// filesystem, not through the `Vfs`) reverse-resolves to a real
    /// Amiga path under one of the configured volumes (see
    /// [`crate::vfs::Vfs::amiga_path_for_host_dir`]), this locks it
    /// (matching every other lock's own `Vfs`-resolved `amiga_path`,
    /// which `CurrentDir`/relative resolution require -- there's no
    /// "raw host path, no Amiga path" lock variant in this runtime),
    /// writes the lock into `pr_HomeDir`
    /// ([`crate::exectask::PR_HOMEDIR_OFFSET`]), and installs the
    /// `PROGDIR:` assign so ordinary path-based calls resolve it too.
    ///
    /// A no-op (leaving `pr_HomeDir` at its `create_current_task`
    /// default of `0`, and `PROGDIR:` unresolvable) if there's no `Vfs`
    /// yet, or `host_dir` isn't under any configured volume -- matching
    /// real AmigaOS's own "no home directory exists" case (resident/ROM
    /// commands), just reached by a different, host-invocation-specific
    /// route here. The `volamos` binary avoids that case for the
    /// program it starts: `VfsConfig::cover_host_dir` gives an uncovered
    /// program directory a volume of its own before the `Vfs` is built,
    /// so this finds it; a nested program from another uncovered
    /// directory can still land here. Must be called *after* [`Self::set_vfs`] (the
    /// reverse lookup needs it) -- `crates/volamos/src/main.rs` calls
    /// this once, right after `set_vfs`, for both the top-level run and
    /// every nested `System()`/`Execute()`/`RunCommand()` one.
    pub fn set_program_dir(&mut self, host_dir: &std::path::Path) {
        let Some(vfs) = self.dos.vfs.as_ref() else {
            return;
        };
        let Some(amiga_path) = vfs.amiga_path_for_host_dir(host_dir) else {
            return;
        };
        let Ok(bptr) = self.dos.lock(
            &mut self.heap,
            &mut self.mem,
            &amiga_path,
            crate::doslock::SHARED_LOCK,
        ) else {
            return;
        };
        self.mem
            .write_u32(self.task + exectask::PR_HOMEDIR_OFFSET, bptr);
        self.dos
            .vfs
            .as_mut()
            .expect("checked above")
            .set_assign("PROGDIR", vec![amiga_path]);
    }

    /// [`Self::set_program_dir`] for a program on a volume held in a disk
    /// image (issue #461): `dir` is its directory as an Amiga path
    /// (`DH0:C/`). Locks it into `pr_HomeDir` and makes `PROGDIR:` mean it;
    /// the `IoErr()` code if it can't.
    pub fn set_program_dir_device(&mut self, dir: &str) -> Result<(), i32> {
        let bptr = self.dos.lock(
            &mut self.heap,
            &mut self.mem,
            dir,
            crate::doslock::SHARED_LOCK,
        )?;
        let addr = crate::guestmem::addr_from_bptr(bptr);
        if self.dos.dev_set_progdir(addr) {
            self.mem
                .write_u32(self.task + exectask::PR_HOMEDIR_OFFSET, bptr);
            Ok(())
        } else {
            self.dos.unlock(&mut self.heap, addr);
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        }
    }

    /// Loads `host_path` as this runtime's own program via a real seglist
    /// (see `crate::dosseg`'s module docs), overriding [`StartConfig::
    /// entry`] with the loaded seglist's own entry point. This is how every
    /// program is loaded (issue #680), as `LoadSeg` does it: each hunk is an
    /// `AllocMem`-style block with the AmigaOS `seg_length`/`next_seg`
    /// framing immediately before it, which a program may rely on -- an
    /// **overlay executable**'s manager (guest code in hunk 0) reads its own
    /// `next_seg` field to find its second hunk before it has made a single
    /// library call, and its `OverlayHeader` needs a real, `Seek`/`Read`-able
    /// `oh_FileHandle` this method's [`crate::dosseg::DosState::
    /// load_seg_from_host_path`] call provides; an executable packer's stub
    /// (the AROS nightly's C: commands) walks the chain to its last segment
    /// and frees it with its `seg_length`. A flat [`crate::loader::load`]
    /// placement gave a program neither: found the hard way, running a real
    /// overlay-linked binary (`AExplorer`, Aminet) and the AROS commands
    /// straight into a wild-PC crash.
    ///
    /// Must be called after [`Self::set_vfs`]/[`Self::set_program_dir`]
    /// if the caller wants those to apply, and before [`Self::run`] (it
    /// overwrites `PC`, which `Runtime::new` already set from
    /// `StartConfig::entry` -- calling this after `run` has started
    /// would be meaningless). Returns the same error a `LoadSeg()` LVO
    /// call would set `IoErr()` to on failure (unreadable file, not a
    /// valid hunk executable, or out of guest heap).
    pub fn load_top_level_program(&mut self, host_path: &std::path::Path) -> Result<(), i32> {
        let bptr = self
            .dos
            .load_seg_from_host_path(&mut self.heap, &mut self.mem, host_path)?;
        self.start_at_seglist(bptr);
        Ok(())
    }

    /// Whether the program called `ColdReboot`, which ended the run (with
    /// status 0, as the exit it stands for): a reset ends everything on a real
    /// machine, and the call never returns.
    pub fn cold_rebooted(&self) -> bool {
        self.cold_reboot
    }

    /// Whether a timer request at `ioreq` is still counting down (tests).
    #[cfg(test)]
    pub(crate) fn has_pending_timer(&self, ioreq: u32) -> bool {
        self.timers.request_deadline(ioreq).is_some()
    }

    /// Where each hunk of the program [`Self::load_top_level_program`] (or
    /// the device form) loaded went, as the flat loader reported it: the
    /// first instruction to run, and the payload address of every hunk in
    /// order, from the seglist [`crate::dosseg::DosState`] recorded. Debug
    /// features that name
    /// addresses (sanitizer reports, `--profile`, `--gdbserver`) use it with
    /// the program's own [`crate::loader::HunkFile`]. `end` is one past the
    /// last segment. `None` before a program is loaded.
    pub fn top_level_load_result(&self) -> Option<crate::loader::LoadResult> {
        if self.top_seglist == 0 {
            return None;
        }
        let allocs = self.dos.seglists.get(&self.top_seglist)?;
        let hunk_addrs: Vec<u32> = allocs
            .iter()
            .map(|alloc| alloc.wrapping_add(crate::dosseg::SEG_HEADER_SIZE))
            .collect();
        let end = allocs
            .iter()
            .map(|&alloc| alloc.wrapping_add(self.mem.read_u32(alloc)))
            .max()
            .unwrap_or(0);
        Some(crate::loader::LoadResult {
            entry: *hunk_addrs.first()?,
            hunk_addrs,
            end,
        })
    }

    /// Makes the seglist `bptr` this runtime's program: execution starts at
    /// its first segment's code.
    fn start_at_seglist(&mut self, bptr: u32) {
        let entry =
            crate::guestmem::addr_from_bptr(bptr).wrapping_add(crate::dosseg::NEXT_SEG_OFFSET);
        self.cpu.set_pc(entry);
        self.top_seglist = bptr;
    }

    /// [`Self::load_top_level_program`] for a program on a volume held in a
    /// disk image (issue #461), by its Amiga name (`DH0:C/prog`). The volume
    /// has to be mounted ([`Self::attach_shared_mounts`]) first.
    pub fn load_top_level_device_program(&mut self, name: &str) -> Result<(), i32> {
        let bptr = self.dos.load_seg(&mut self.heap, &mut self.mem, name)?;
        self.start_at_seglist(bptr);
        Ok(())
    }

    /// Starts the loaded program as an AmigaDOS Shell (`L:Shell-Seg`) --
    /// issue #20 -- instead of as an ordinary command.
    ///
    /// A 3.x Shell is a seglist with BCPL linkage: its code starts with
    /// the obsolete initialisation entry (a call there raises
    /// `AN_CLIObsolete`, which is what running `Shell-Seg` as a plain
    /// program does), and the entry a process is meant to start at is
    /// the BCPL call-in at **+8** into the first segment's code. There
    /// `D1` is the `BPTR` of the startup parameter packet and `D2` the
    /// stack size and `A6` the return address (BCPL linkage); `A0`/`D0`
    /// are unused. (`vamos -x` starts it the same
    /// way, with `D1` = 0, which a 3.9 Shell accepts; the 3.2 Shell
    /// treats a null packet as an obsolete call and raises
    /// `AN_CLIObsolete`, so a packet is built here.)
    ///
    /// The packet is a `DosPacket` of type 1 (`ACTION_RUN`) with
    /// `dp_Res1`/`dp_Res2` zero ("correct startup"), linked to a message
    /// whose reply port is host-owned with nothing to signal: the Shell
    /// replies it when it ends, as it would to the process that created
    /// it. Read off the 3.2 Shell's own startup code.
    ///
    /// Must be called after [`Self::load_top_level_program`], before
    /// [`Self::run`]. The process keeps the CLI the runtime gave it.
    pub fn start_as_shell(&mut self) -> Result<(), String> {
        const DOS_PACKET_SIZE: u32 = 48;
        // `struct Message`: a `Node` (14) + `mn_ReplyPort` (4) + `mn_Length` (2).
        const MESSAGE_SIZE: u32 = 20;
        const ACTION_RUN: u32 = 1;
        let heap_full = || "the guest heap is full".to_string();
        if self.top_seglist == 0 {
            return Err("the Shell must be loaded before it is started".to_string());
        }
        let code = crate::guestmem::addr_from_bptr(self.top_seglist)
            .wrapping_add(crate::dosseg::NEXT_SEG_OFFSET);
        let stack_size = self
            .mem
            .read_u32(self.task + exectask::TC_SPUPPER)
            .wrapping_sub(self.mem.read_u32(self.task + exectask::TC_SPLOWER));

        let reply_port = self
            .heap
            .alloc(&mut self.mem, crate::execlist::MSGPORT_SIZE)
            .map_err(|_| heap_full())?;
        crate::execlist::init_msg_port_fields(&mut self.mem, reply_port, 0);
        let msg = self
            .heap
            .alloc(&mut self.mem, MESSAGE_SIZE)
            .map_err(|_| heap_full())?;
        let packet = self
            .heap
            .alloc(&mut self.mem, DOS_PACKET_SIZE)
            .map_err(|_| heap_full())?;
        for i in 0..MESSAGE_SIZE {
            self.mem.write_u8(msg + i, 0);
        }
        for i in 0..DOS_PACKET_SIZE {
            self.mem.write_u8(packet + i, 0);
        }
        self.mem
            .write_u32(msg + crate::execlist::MN_REPLYPORT, reply_port);
        self.mem.write_u32(msg + crate::execlist::LN_NAME, packet);
        // dp_Link, dp_Port, dp_Type; dp_Res1/dp_Res2 stay 0.
        self.mem.write_u32(packet, msg);
        self.mem.write_u32(packet + 4, reply_port);
        self.mem.write_u32(packet + 8, ACTION_RUN);

        // pr_SegList: the segment array the Shell rearranges (entry 3 is
        // the running program, which it moves to entry 4). Eight entries,
        // zeroed, the first being the count BCPL binding scans (2 for a
        // C/assembler program, per the AmigaDOS Manual).
        let segs = self
            .heap
            .alloc(&mut self.mem, 8 * 4)
            .map_err(|_| heap_full())?;
        for i in 0..8 {
            self.mem.write_u32(segs + 4 * i, 0);
        }
        self.mem.write_u32(segs, 2);
        self.mem.write_u32(segs + 12, self.top_seglist);
        self.mem.write_u32(
            self.task + exectask::PR_SEGLIST_OFFSET,
            crate::guestmem::bptr_from_addr(segs),
        );

        // A Shell has no command line: drop the placeholder the runtime
        // left to be read back from `Input()`, or its first read finds an
        // empty line.
        self.dos.input_buf.clear();
        self.dos.input_pos = 0;

        self.shell_packet = packet;
        self.cpu.set_pc(code.wrapping_add(8));
        // BCPL linkage: the call-in is entered with the return address in
        // `A6`, and the 3.1 Shell's returns with `jmp (a6)` (46.10's with
        // `rts`, which the initial stack already covers). That is where the
        // process ends.
        self.cpu
            .set_address_register(AddressRegister(6), EXIT_STUB_ADDR);
        self.cpu.set_address_register(AddressRegister(0), 0);
        self.cpu.set_data_register(DataRegister(0), 0);
        self.cpu
            .set_data_register(DataRegister(1), crate::guestmem::bptr_from_addr(packet));
        self.cpu.set_data_register(DataRegister(2), stack_size);
        Ok(())
    }

    /// Makes this run start the way Workbench starts a program (issue
    /// #345) rather than the way a shell does: no CLI (`pr_CLI` = 0),
    /// no command line (`A0`/`D0` = 0), and a `WBStartup` message
    /// already queued on the process's `pr_MsgPort`, which the C
    /// runtimes' startup code (libnix, newlib, clib2) `WaitPort`s for
    /// and `GetMsg`s before calling `main(0, wbmsg)`.
    ///
    /// The message follows `<workbench/startup.h>` (NDK 3.2): `sm_Process`
    /// is `pr_MsgPort`, `sm_Segment` the loaded seglist, `sm_ToolWindow`
    /// `NULL`, and `sm_ArgList` has `tool` as entry 0 and then one entry
    /// per `projects` item -- each a `{wa_Lock, wa_Name}` pair, the lock
    /// on the file's directory and the name relative to it, as
    /// Workbench builds them for a project icon double-click. Its
    /// `mn_ReplyPort` is a host-owned port with nothing to signal, so
    /// the program's `ReplyMsg` (which its startup code does just
    /// before it exits) is observable through
    /// [`Self::workbench_message_replied`]. The return code is taken
    /// from the exit exactly as for a shell start, since Workbench's
    /// "wait for the reply" is the program finishing.
    ///
    /// Must be called after [`Self::set_vfs`] and
    /// [`Self::load_top_level_program`], before [`Self::run`]. Fails,
    /// with a message for the user, when a file's directory is not under
    /// any configured volume (no lock can name it) or the heap is full.
    pub fn start_as_workbench(
        &mut self,
        tool: &std::path::Path,
        projects: &[std::path::PathBuf],
    ) -> Result<(), String> {
        const SM_PROCESS: u32 = 20;
        const SM_SEGMENT: u32 = 24;
        const SM_NUMARGS: u32 = 28;
        const SM_TOOLWINDOW: u32 = 32;
        const SM_ARGLIST: u32 = 36;
        const WBSTARTUP_SIZE: u32 = 40;
        const WBARG_SIZE: u32 = 8;
        let heap_full = || "the guest heap is full".to_string();

        if self.top_seglist == 0 {
            return Err("the program must be loaded before a Workbench start".to_string());
        }

        // No CLI: free what create_current_task gave this process.
        let task = self.task;
        let cli =
            crate::guestmem::addr_from_bptr(self.mem.read_u32(task + exectask::PR_CLI_OFFSET));
        if cli != 0 {
            let name = crate::guestmem::addr_from_bptr(
                self.mem.read_u32(cli + exectask::CLI_COMMAND_NAME_OFFSET),
            );
            if name != 0 {
                let _ = self.heap.free(name);
            }
            let _ = self.heap.free(cli);
            self.mem.write_u32(task + exectask::PR_CLI_OFFSET, 0);
        }
        self.cpu.set_address_register(AddressRegister(0), 0);
        self.cpu.set_data_register(DataRegister(0), 0);
        // The command-line copy create_current_task made for A0/D0.
        let args = self.mem.read_u32(task + exectask::PR_ARGUMENTS_OFFSET);
        if args != 0 {
            let _ = self.heap.free(args);
        }
        self.mem.write_u32(task + exectask::PR_ARGUMENTS_OFFSET, 0);
        self.dos.input_buf.clear();

        let files: Vec<&std::path::Path> = std::iter::once(tool)
            .chain(projects.iter().map(|p| p.as_path()))
            .collect();
        // Workbench only passes icons that exist.
        if let Some(missing) = files.iter().find(|f| !f.is_file()) {
            return Err(format!("{}: no such file", missing.display()));
        }

        let arglist = self
            .heap
            .alloc(&mut self.mem, WBARG_SIZE * files.len() as u32)
            .map_err(|_| heap_full())?;
        for (i, file) in files.iter().enumerate() {
            let name = file
                .file_name()
                .ok_or_else(|| format!("{}: not a file name", file.display()))?
                .to_string_lossy()
                .into_owned();
            let dir = match file.parent() {
                Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                _ => std::path::PathBuf::from("."),
            };
            let vfs = self.dos.vfs.as_ref().ok_or("no volumes are configured")?;
            let amiga_dir = vfs.amiga_path_for_host_dir(&dir).ok_or_else(|| {
                format!(
                    "{}: its directory is not under any volume \
                     (the CLI adds one for it; an embedder must configure it)",
                    file.display()
                )
            })?;
            let lock = self
                .dos
                .lock(
                    &mut self.heap,
                    &mut self.mem,
                    &amiga_dir,
                    crate::doslock::SHARED_LOCK,
                )
                .map_err(|e| format!("{}: cannot lock {amiga_dir} (error {e})", file.display()))?;
            let name_addr = self
                .heap
                .alloc(&mut self.mem, name.len() as u32 + 1)
                .map_err(|_| heap_full())?;
            crate::guestmem::write_c_string(&mut self.mem, name_addr, name.as_bytes());
            let entry = arglist + WBARG_SIZE * i as u32;
            self.mem.write_u32(entry, lock);
            self.mem.write_u32(entry + 4, name_addr);
        }

        let reply_port = self
            .heap
            .alloc(&mut self.mem, crate::execlist::MSGPORT_SIZE)
            .map_err(|_| heap_full())?;
        crate::execlist::init_msg_port_fields(&mut self.mem, reply_port, 0);
        let msg = self
            .heap
            .alloc(&mut self.mem, WBSTARTUP_SIZE)
            .map_err(|_| heap_full())?;
        for i in 0..WBSTARTUP_SIZE {
            self.mem.write_u8(msg + i, 0);
        }
        self.mem
            .write_u32(msg + crate::execlist::MN_REPLYPORT, reply_port);
        self.mem
            .write_u16(msg + crate::execlist::MN_LENGTH, WBSTARTUP_SIZE as u16);
        self.mem
            .write_u32(msg + SM_PROCESS, task + exectask::PR_MSGPORT_OFFSET);
        self.mem.write_u32(msg + SM_SEGMENT, self.top_seglist);
        self.mem.write_u32(msg + SM_NUMARGS, files.len() as u32);
        self.mem.write_u32(msg + SM_TOOLWINDOW, 0);
        self.mem.write_u32(msg + SM_ARGLIST, arglist);
        crate::execlist::put_msg_impl(
            &mut self.mem,
            task + exectask::PR_MSGPORT_OFFSET,
            msg,
            crate::execlist::NT_MESSAGE,
        );
        self.wb_message = msg;
        Ok(())
    }

    /// `--cpu-library`: arranges for the real `68040.library`/
    /// `68060.library` (or any library) named by `open_name`, a path
    /// `OpenLibrary` can resolve, to be opened *before the program runs*, as
    /// `SetPatch` does at boot. Call once, after the program is loaded and
    /// any `start_as_*` has chosen where it starts, and before [`Self::run`].
    ///
    /// A library's init can only run from inside a guest `OpenLibrary`
    /// (it is guest code, entered through the trampoline), so this plants a
    /// small prologue in guest memory and starts there. It saves every
    /// register, calls `OpenLibrary(open_name, 0)`, stores the result in a
    /// cell ([`Self::cpu_library_open_failed`] reads it) and, on success,
    /// restores the registers and jumps to the program's real start. On
    /// `NULL` it ends the run at the exit stub, so the guest never runs
    /// against a half-set-up CPU; the caller reports it
    /// ([`Self::cpu_library_open_failed`]).
    ///
    /// Also puts an `input.device` node on `ExecBase.DeviceList`, which the
    /// real libraries look for (and `Alert` without) and which volamos has
    /// no device behind. It is only a list node: `OpenDevice` never
    /// consults that list, so a guest opening `input.device` still fails as
    /// before. Added only here so nothing else sees a device that is not
    /// there. It has a jump table all the same, because MMULib's libraries
    /// `SetFunction` its `BeginIO`: without one the `JMP` landed in whatever
    /// was below the node, the end of the program's BSS (issue #705). The
    /// vectors return 0, as nothing can have an I/O request to pass them, and
    /// for `PeekQualifier` that says no qualifier key is held.
    pub fn prepare_cpu_library(&mut self, open_name: &str) -> Result<(), String> {
        const NT_DEVICE: u8 = 3;
        if self.cpu_library_cell != 0 {
            return Err("a CPU library is already prepared for this run".to_string());
        }
        let heap_full = || "the guest heap is full".to_string();

        // The DeviceList node: a base with a device's six vectors and
        // `PeekQualifier` (-42, NDK `input_lib.i`), which all go to one
        // routine, kept with the name in a block of its own.
        const ROUTINE: u32 = 0x7000_4E75; // moveq #0,d0; rts
        let device_name = b"input.device\0";
        let routine = self
            .heap
            .alloc(&mut self.mem, 4 + device_name.len() as u32)
            .map_err(|_| heap_full())?;
        self.mem.write_u32(routine, ROUTINE);
        for (i, &b) in device_name.iter().enumerate() {
            self.mem.write_u8(routine + 4 + i as u32, b);
        }
        let node = crate::execlib::build_library(
            &mut self.mem,
            &mut self.heap,
            LIB_STRUCT_SIZE,
            0,
            &[routine; 7],
            None,
        )
        .map_err(|_| heap_full())?
        .base;
        self.mem
            .write_u8(node + crate::execlist::LN_TYPE, NT_DEVICE);
        self.mem
            .write_u32(node + crate::execlist::LN_NAME, routine + 4);
        crate::execlist::add_tail_impl(
            &mut self.mem,
            EXEC_LIBRARY_BASE + EXEC_BASE_DEVICELIST_OFFSET,
            node,
        );

        self.install_rom_residents()?;

        // The prologue (see the method's doc): 48 bytes of code, then the
        // name, then the result cell, all one heap block.
        const CODE_LEN: u32 = 48;
        let name = open_name.as_bytes();
        let name_len = name.len() as u32 + 1;
        let cell_offset = (CODE_LEN + name_len + 3) & !3;
        let block = self
            .heap
            .alloc(&mut self.mem, cell_offset + 4)
            .map_err(|_| heap_full())?;
        let entry = self.cpu.pc();
        let name_addr = block + CODE_LEN;
        let cell = block + cell_offset;

        let mut code: Vec<u8> = Vec::with_capacity(CODE_LEN as usize);
        let mut word = |w: u16| code.extend_from_slice(&w.to_be_bytes());
        word(0x48E7); // movem.l d0-d7/a0-a6,-(sp)
        word(0xFFFE);
        word(0x2C78); // movea.l 4.w,a6
        word(0x0004);
        word(0x43F9); // lea name.l,a1
        word((name_addr >> 16) as u16);
        word(name_addr as u16);
        word(0x7000); // moveq #0,d0
        word(0x4EAE); // jsr -552(a6): OpenLibrary
        word(0xFDD8);
        word(0x23C0); // move.l d0,cell.l
        word((cell >> 16) as u16);
        word(cell as u16);
        word(0x4A80); // tst.l d0
        word(0x6608); // bne.s +8: opened
        word(0x7014); // moveq #20,d0
        word(0x4EF9); // jmp EXIT_STUB_ADDR.l: end the run, whatever the stack holds
        word((EXIT_STUB_ADDR >> 16) as u16);
        word(EXIT_STUB_ADDR as u16);
        word(0x4CDF); // movem.l (sp)+,d0-d7/a0-a6
        word(0x7FFF);
        word(0x4EF9); // jmp entry.l
        word((entry >> 16) as u16);
        word(entry as u16);
        debug_assert_eq!(code.len() as u32, CODE_LEN);
        for (i, &b) in code.iter().enumerate() {
            self.mem.write_u8(block + i as u32, b);
        }
        for (i, &b) in name.iter().enumerate() {
            self.mem.write_u8(name_addr + i as u32, b);
        }
        self.mem.write_u8(name_addr + name.len() as u32, 0);
        self.mem.write_u32(cell, 1); // "not failed" until the open stores its result

        self.cpu_library_cell = cell;
        self.cpu_library_name = Some(open_name.to_string());
        self.registry.cpu_library = Some(open_name.to_string());
        self.cpu.set_pc(block);
        Ok(())
    }

    /// Gives `ExecBase.ResModules` the two ROM modules `mmu.library` looks
    /// for, so `FindResident("expansion.library")` finds something, as it
    /// does on a booted Amiga. Part of [`Self::prepare_cpu_library`].
    ///
    /// `mmu.library` 47.x has a routine that asks "is this address in the
    /// Kickstart ROM?": its ROM *starts* 32 bytes past the
    /// `expansion.library` romtag and *ends* at the next `ResModules` entry
    /// above that (or 256 KB on, if there is none); without the romtag it
    /// raises the recoverable alert `0x3e12800a` (and answers "no"). volamos
    /// has no ROM, so the two residents are put [`Self::STAND_IN_GAP`]
    /// (64) bytes apart at the start of one heap block: the "ROM" the
    /// routine sees is the 32 bytes from +32 to +64, which hold nothing but
    /// the first stand-in's own tail. The names and the array follow the
    /// second resident, outside the window, and every address it is asked
    /// about is correctly "not ROM".
    ///
    /// These are stand-ins and nothing more: bare romtags with a name, a
    /// version, an id string and no `rt_Init`, so `InitResident` on them
    /// would do nothing useful. They exist only with `--cpu-library`; a
    /// plain run keeps its empty array.
    fn install_rom_residents(&mut self) -> Result<(), String> {
        use crate::execlib::{
            RESIDENT_SIZE, RT_ENDSKIP_OFFSET, RT_IDSTRING_OFFSET, RT_MATCHTAG_OFFSET,
            RT_NAME_OFFSET, RT_TYPE_OFFSET, RT_VERSION_OFFSET,
        };
        const NT_LIBRARY: u8 = 9;
        let heap_full = || "the guest heap is full".to_string();
        // (name, id string): what `Version`-style tools would print.
        let modules: [(&[u8], &[u8]); 2] = [
            (
                b"expansion.library\0",
                b"expansion 40.2 (volamos stand-in)\r\n\0",
            ),
            (b"exec.library\0", b"exec 40.10 (volamos stand-in)\r\n\0"),
        ];
        let strings_at = Self::STAND_IN_GAP + RESIDENT_SIZE;
        let strings_len: u32 = modules
            .iter()
            .map(|(n, i)| (n.len() + i.len()) as u32)
            .sum();
        let array_at = (strings_at + strings_len + 3) & !3;
        let block = self
            .heap
            .alloc(&mut self.mem, array_at + 12)
            .map_err(|_| heap_full())?;
        for i in 0..array_at + 12 {
            self.mem.write_u8(block + i, 0);
        }
        let mut string_addr = block + strings_at;
        for (n, (name, id)) in modules.iter().enumerate() {
            let resident = block + n as u32 * Self::STAND_IN_GAP;
            self.mem.write_u16(resident, crate::execlib::RTC_MATCHWORD);
            self.mem.write_u32(resident + RT_MATCHTAG_OFFSET, resident);
            self.mem
                .write_u32(resident + RT_ENDSKIP_OFFSET, resident + RESIDENT_SIZE);
            self.mem
                .write_u8(resident + RT_VERSION_OFFSET, LIBRARY_VERSION as u8);
            self.mem.write_u8(resident + RT_TYPE_OFFSET, NT_LIBRARY);
            self.mem.write_u32(resident + RT_NAME_OFFSET, string_addr);
            for (i, &b) in name.iter().enumerate() {
                self.mem.write_u8(string_addr + i as u32, b);
            }
            string_addr += name.len() as u32;
            self.mem
                .write_u32(resident + RT_IDSTRING_OFFSET, string_addr);
            for (i, &b) in id.iter().enumerate() {
                self.mem.write_u8(string_addr + i as u32, b);
            }
            string_addr += id.len() as u32;
        }
        // The array: both residents and the NULL that ends it.
        let array = block + array_at;
        self.mem.write_u32(array, block);
        self.mem.write_u32(array + 4, block + Self::STAND_IN_GAP);
        self.mem.write_u32(array + 8, 0);
        self.mem
            .write_u32(EXEC_LIBRARY_BASE + EXEC_BASE_RESMODULES_OFFSET, array);
        Ok(())
    }

    /// Distance between the two stand-in residents ([`Self::install_rom_residents`]).
    const STAND_IN_GAP: u32 = 0x40;

    /// The guest address ranges of the CPU library's own code (its loaded
    /// segments), once it has been opened: empty before, or if it never
    /// was. For [`Self::exempt_cpu_library_from_sanitizer`].
    pub fn cpu_library_code_ranges(&self) -> Vec<(u32, u32)> {
        let Some(name) = &self.cpu_library_name else {
            return Vec::new();
        };
        let Some(library) = self.registry.loaded_library(name) else {
            return Vec::new();
        };
        self.seglist_allocations(library.seglist_bptr)
            .map(|(alloc, size)| (alloc, alloc + size))
            .collect()
    }

    /// Whether `pc` is in the code of the CPU library (`--cpu-library`).
    fn in_cpu_library(&self, pc: u32) -> bool {
        self.cpu_library_code_ranges()
            .iter()
            .any(|&(start, end)| (start..end).contains(&pc))
    }

    /// Under `--sanitize` with `--cpu-library`: removes from the sanitizer's
    /// report whatever the CPU library's own code did. That code is vendor
    /// code written for the real CPU and standing in for its microcode: the
    /// 68040 FPSP, for one, works in the stack below `SP` while it
    /// rearranges an exception frame, which the sanitizer rightly reports
    /// from a program but is not a bug here. Violations from the program
    /// under test, and from any other library, stay. Returns how many events
    /// were dropped. Call after the run, before reporting.
    pub fn exempt_cpu_library_from_sanitizer(&mut self) -> u64 {
        let ranges = self.cpu_library_code_ranges();
        if ranges.is_empty() {
            return 0;
        }
        self.mem
            .shadow()
            .map_or(0, |shadow| shadow.forget_violations_in(&ranges))
    }

    /// After a [`Self::prepare_cpu_library`] run: whether the library's
    /// `OpenLibrary` returned `NULL` (its init refused, or a library it
    /// needs, `mmu.library` for the real ones, could not be opened).
    pub fn cpu_library_open_failed(&self) -> bool {
        self.cpu_library_cell != 0 && self.mem.read_u32(self.cpu_library_cell) == 0
    }

    /// After a [`Self::prepare_cpu_library`] run whose open succeeded:
    /// whether `ExecBase.AttnFlags` still has `AFF_FPU40` without
    /// `AFF_68881`. A 68040/68060 library sets `AFF_68881 | AFF_68882` once
    /// its handlers are in; one that does not leaves programs that test
    /// `AFF_68881` for an FPU (ixemul.library's init, for one) seeing none.
    pub fn cpu_library_left_fpu_flags_clear(&self) -> bool {
        const AFF_68881: u16 = 1 << 4;
        const AFF_FPU40: u16 = 1 << 6;
        if self.cpu_library_cell == 0 || self.cpu_library_open_failed() {
            return false;
        }
        let flags = self
            .mem
            .read_u16(EXEC_LIBRARY_BASE + EXEC_BASE_ATTNFLAGS_OFFSET);
        flags & AFF_FPU40 != 0 && flags & AFF_68881 == 0
    }

    /// For a [`Self::start_as_shell`] run: the return code the Shell
    /// replied its startup packet with (`dp_Res1`: the last command's
    /// return code, as the AmigaDOS Manual's Shell protocol has it), or
    /// `None` for any other start or if the Shell never replied.
    pub fn shell_return_code(&self) -> Option<i32> {
        const DP_LINK: u32 = 0;
        const DP_RES1: u32 = 12;
        if self.shell_packet == 0 {
            return None;
        }
        // A reply turns the packet's message into a reply message
        // (`PutMsg` to its reply port, as `ReplyPkt` does), whichever
        // process sends it: that, not `dp_Port` naming this task's port,
        // is what says the Shell answered.
        let msg = self.mem.read_u32(self.shell_packet + DP_LINK);
        let replied = msg != 0
            && self.mem.read_u8(msg + crate::execlist::LN_TYPE) == crate::execlist::NT_REPLYMSG;
        replied.then(|| self.mem.read_u32(self.shell_packet + DP_RES1) as i32)
    }

    /// For a [`Self::start_as_workbench`] run: whether the program has
    /// replied to its `WBStartup` message (`None` for a shell start).
    /// Workbench's startup code replies as it exits, so `Some(false)`
    /// after the run means the program skipped that protocol.
    pub fn workbench_message_replied(&self) -> Option<bool> {
        (self.wb_message != 0).then(|| {
            self.mem.read_u8(self.wb_message + crate::execlist::LN_TYPE)
                == crate::execlist::NT_REPLYMSG
        })
    }

    /// Installs a host-side `System()`/`Execute()` runner callback (Phase
    /// 3 stage 7) -- see [`crate::dosseg`]'s module docs for why this
    /// indirection exists and what a CLI's callback is expected to do
    /// (build and run a nested `Runtime`). Without one, `System`/
    /// `Execute` fail cleanly (documented `IoErr()`/`BOOL` failure, not a
    /// loud [`RuntimeError`]) -- see [`crate::dosseg::DosState::system`]/
    /// [`crate::dosseg::DosState::execute`].
    pub fn set_system_runner(
        &mut self,
        runner: impl FnMut(&crate::dosseg::SystemRequest) -> i32 + 'static,
    ) {
        self.dos.system_runner = Some(Box::new(runner));
    }

    /// Sets a local (`LV_VAR`) variable of the initial process, as a
    /// guest `SetVar(name, value, len, LV_VAR)` would: the name is
    /// matched case-insensitively and the value is stored as given.
    /// Call it before [`Runtime::run`]. A `System()` runner uses it to
    /// hand a nested program the caller's variables (see
    /// [`crate::dosseg::SystemRequest::local_vars`]).
    pub fn set_local_var(&mut self, name: &[u8], value: &[u8]) {
        self.dos
            .local_vars
            .insert(crate::dosvar::local_key(name), value.to_vec());
        let process = self.tasks.current();
        crate::dosvar::sync_local_var_node(
            &mut self.heap,
            &mut self.mem,
            &mut self.dos,
            process,
            name,
        );
    }

    /// Mutable access to the library table, so callers can register
    /// additional handlers (or override the default `PutStr`) before
    /// [`Runtime::run`].
    pub fn library_table_mut(&mut self) -> &mut LibraryTable<C> {
        &mut self.table
    }

    /// The `scsi.device` units, to hand to a nested runtime
    /// ([`Self::attach_shared_disks`]).
    pub fn shared_disks(&self) -> Vec<crate::scsidev::SharedDisk> {
        self.disks.shared_disks()
    }

    /// Gives this runtime the `scsi.device` units another runtime has, with
    /// the same disks and media: what a `System()`/`Execute()` child needs
    /// to open the unit its parent has, and to eject the disk the parent
    /// is using.
    pub fn attach_shared_disks(
        &mut self,
        disks: &[crate::scsidev::SharedDisk],
    ) -> Result<(), String> {
        for disk in disks {
            let unit_struct = self
                .heap
                .alloc(&mut self.mem, crate::scsidev::UNIT_STRUCT_SIZE)
                .map_err(|_| "the guest heap is full".to_string())?;
            for i in 0..crate::scsidev::UNIT_STRUCT_SIZE {
                self.mem.write_u8(unit_struct + i, 0);
            }
            self.mem.write_u8(unit_struct + crate::execlist::LN_TYPE, 4); // NT_MSGPORT
            self.disks.attach(disk.clone(), unit_struct);
        }
        Ok(())
    }

    /// Syncs every writable disk image, as the run ends, and returns what
    /// failed (the units also sync as the runtime is dropped, but nothing
    /// can report an error from there).
    pub fn sync_disks(&mut self) -> Vec<String> {
        self.disks.close_all()
    }

    /// Gives `scsi.device` a unit backed by the disk image `spec` names
    /// (issue #461): the file is opened and locked here, so a bad path, a
    /// file already in use, or a taken unit number is an error before the
    /// guest starts. Returns the unit number it got -- the one `spec` asked
    /// for, or the lowest free one -- and what is wrong with the disk's
    /// partition table, if it has one that is damaged: the disk is attached
    /// as it is, since repairing the table is what the guest's partitioning
    /// tools are for.
    pub fn add_disk_image(
        &mut self,
        spec: &crate::diskimage::DiskImageSpec,
    ) -> Result<(u32, Vec<String>), String> {
        let unit = spec.unit.unwrap_or_else(|| self.disks.next_free_unit());
        if self.disks.has_unit(unit) {
            return Err(format!(
                "scsi.device unit {unit} is already used by another disk image"
            ));
        }
        // The same file named twice (a global config and a project one, or
        // a config and the command line) is one image, not a lock to fight.
        let path = spec
            .path
            .canonicalize()
            .unwrap_or_else(|_| spec.path.clone());
        if let Some(other) = self.disks.unit_of_image(&path) {
            return Err(format!(
                "disk image {} is already attached as scsi.device unit {other}",
                spec.path.display()
            ));
        }
        let mut image = crate::diskimage::open_image(&spec.path, spec.read_only)?;
        let mut warnings = Vec::new();
        let total = image.total_blocks();
        let geometry = match crate::rdbdisk::PartitionTable::read(&mut *image) {
            Ok(Some(table)) => {
                warnings.extend(table.issues.iter().map(|issue| {
                    format!(
                        "{}: the partition table has a problem: {issue}",
                        spec.path.display()
                    )
                }));
                table.geometry(total)
            }
            Ok(None) => None,
            Err(e) => {
                warnings.push(format!(
                    "{}: the partition table can't be read: {e}",
                    spec.path.display()
                ));
                None
            }
        }
        .unwrap_or_else(|| crate::diskimage::Geometry::for_sectors(total));
        let unit_struct = self
            .heap
            .alloc(&mut self.mem, crate::scsidev::UNIT_STRUCT_SIZE)
            .map_err(|_| "the guest heap is full".to_string())?;
        for i in 0..crate::scsidev::UNIT_STRUCT_SIZE {
            self.mem.write_u8(unit_struct + i, 0);
        }
        self.mem.write_u8(unit_struct + crate::execlist::LN_TYPE, 4); // NT_MSGPORT
        self.disks.add_unit_with(
            unit,
            image,
            unit_struct,
            path.display().to_string(),
            spec.removable,
            geometry,
        );
        if spec.mount_all {
            let dev = self
                .disks
                .device_of(unit)
                .expect("the unit was added just above");
            warnings.extend(self.mount_all_partitions(&spec.path, dev, !spec.read_only)?);
        }
        if let Some(name) = &spec.mount {
            let dev = self
                .disks
                .device_of(unit)
                .expect("the unit was added just above");
            let vol =
                crate::ffsvol::FfsVolume::open(dev, !spec.read_only, spec.partition.as_deref())
                    .map_err(|e| {
                        format!("{}: can't mount it as {name}: {e}", spec.path.display())
                    })?;
            self.dos
                .mount_device_volume(name, std::rc::Rc::new(std::cell::RefCell::new(vol)))?;
        }
        Ok((unit, warnings))
    }

    /// `,mountall`: mounts every OFS/FFS partition of the RDB on `dev` as a
    /// volume under its drive name. A disk with no partition table is an
    /// error; a partition that isn't an OFS/FFS filesystem, has a name that
    /// can't be a volume's, or can't be mounted (damaged, or its name taken)
    /// is a warning, so the rest still are.
    fn mount_all_partitions(
        &mut self,
        path: &std::path::Path,
        dev: crate::diskimage::SharedBlockDevice,
        writable: bool,
    ) -> Result<Vec<String>, String> {
        let table = crate::rdbdisk::PartitionTable::read(&mut *dev.borrow_mut())
            .map_err(|e| format!("{}: can't read the partition table: {e}", path.display()))?
            .ok_or_else(|| {
                format!(
                    "{}: mountall needs a disk with a partition table; use mount=NAME for \
                     one without",
                    path.display()
                )
            })?;
        let mut warnings = Vec::new();
        let mut mounted = 0;
        let mut seen: Vec<String> = Vec::new();
        for partition in table.partitions() {
            let name = &partition.name;
            if amiga_ffs::Variant::from_dostype(partition.dos_type).is_none() {
                // Not a filesystem this can read (PFS, SFS, ...): say so,
                // or the partition just seems to be missing.
                warnings.push(format!(
                    "{}: partition {name} isn't OFS or FFS (DosType {:#010X}), not mounted",
                    path.display(),
                    partition.dos_type
                ));
                continue;
            }
            // A name no path can reach, or one that opening by name would
            // resolve to another partition.
            if name.is_empty() || name.contains([':', '/']) {
                warnings.push(format!(
                    "{}: a partition's name {name:?} can't be a volume name, not mounted",
                    path.display()
                ));
                continue;
            }
            if seen.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                warnings.push(format!(
                    "{}: another partition is already called {name}, not mounted",
                    path.display()
                ));
                continue;
            }
            seen.push(name.clone());
            let result = crate::ffsvol::FfsVolume::open(dev.clone(), writable, Some(name))
                .map_err(|e| e.to_string())
                .and_then(|vol| {
                    self.dos
                        .mount_device_volume(name, std::rc::Rc::new(std::cell::RefCell::new(vol)))
                });
            match result {
                Ok(()) => mounted += 1,
                Err(e) => warnings.push(format!(
                    "{}: can't mount partition {name}: {e}",
                    path.display()
                )),
            }
        }
        if mounted == 0 {
            return Err(format!(
                "{}: mountall found no partition it could mount{}",
                path.display(),
                if warnings.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", warnings.join("; "))
                }
            ));
        }
        Ok(warnings)
    }

    /// The `scsi.device` units and the device volumes, to hand to a nested
    /// runtime ([`Self::attach_shared_mounts`]).
    pub fn shared_mounts(&self) -> SharedMounts {
        SharedMounts {
            disks: self.shared_disks(),
            volumes: self.dos.device_volumes(),
            cwd: self.dos.dev_cwd(),
            command_dirs: self.dos.command_dirs.clone(),
        }
    }

    /// Gives this runtime what another has mounted: the same disks, and the
    /// same filesystem service for each device volume.
    pub fn attach_shared_mounts(&mut self, mounts: &SharedMounts) -> Result<(), String> {
        self.attach_shared_disks(&mounts.disks)?;
        for v in &mounts.volumes {
            self.dos.mount_device_volume(&v.name, v.vol.clone())?;
        }
        if let Some((vol, handle)) = mounts.cwd {
            self.dos.dev_adopt_cwd(vol, handle);
        }
        // After the volumes: a directory on one can be locked. A directory
        // that can't be is not reported again: the program that started this
        // one already reported it, or it is one only this run's caller had.
        let _ = self.set_command_dirs(&mounts.command_dirs);
        Ok(())
    }

    /// Gives the initial process the command path `dirs` (Amiga paths): its
    /// `cli_CommandDir`, which the `Path` command shows and edits, and which
    /// a bare command name given to `System()`/`Execute()`/`Run` is looked
    /// for in after the current directory and before `C:`. Returns the
    /// directories that could not be locked, which are left out. After the
    /// volumes and any disk images are in place.
    pub fn set_command_dirs(&mut self, dirs: &[String]) -> Vec<String> {
        self.dos
            .seed_command_dirs(&mut self.heap, &mut self.mem, self.task, dirs)
    }

    /// Mutable access to the guest heap, so handlers/tests can allocate
    /// guest-visible structures directly.
    pub fn heap_mut(&mut self) -> &mut GuestHeap {
        &mut self.heap
    }

    /// The guest heap and memory together, for a test that has to allocate
    /// a guest structure (`heap.alloc` takes the memory) and fill it.
    #[cfg(test)]
    pub(crate) fn heap_and_memory_mut(&mut self) -> (&mut GuestHeap, &mut C::Memory) {
        (&mut self.heap, &mut self.mem)
    }

    /// Replaces the runtime's guest heap wholesale -- e.g. to shrink or
    /// grow it relative to what [`StartConfig::load_end`] implied, or to
    /// swap in a heap with pre-existing allocations for a test. Note
    /// this does *not* move the already-allocated command-line buffer
    /// [`Runtime::new`] placed on the *old* heap; callers replacing the
    /// heap should generally do so before relying on `A0`/`D0`.
    pub fn set_heap(&mut self, heap: GuestHeap) {
        self.heap = heap;
    }

    /// Turns on the guest heap's sanitizer bookkeeping: redzones either
    /// side of every subsequent allocation, and a free quarantine that
    /// delays reusing freed addresses (see `crate::guestmem`'s
    /// sanitizer-mode docs). Pairs with
    /// [`crate::memory::FlatMemory::enable_sanitizer`], which installs
    /// the shadow map the redzones get poisoned in -- this method only
    /// arranges for the *address space* to be reserved; `crate::execmem`'s
    /// `AllocMem`/`FreeMem` handlers do the poisoning, since they are
    /// the ones that know an allocation just came into existence.
    ///
    /// Deliberately a method on the already-built `Runtime` rather than
    /// a [`StartConfig`] field: the heap is created inside
    /// [`Runtime::new`] from `load_end` and the computed stack base, and
    /// threading a flag through `StartConfig` would mean touching every
    /// one of its construction sites (including a great many tests) for
    /// a setting only the CLI's `--sanitize` path ever sets. Calling
    /// this straight after `Runtime::new` costs nothing: the redzone and
    /// quarantine settings apply to subsequent allocations, and the only
    /// allocations `Runtime::new` itself has made by then are the
    /// runtime's own internal guest structures, which no guest bug can
    /// overrun from the outside anyway.
    /// Turns on `--dirty-heap` (issue #80): every subsequent
    /// non-`MEMF_CLEAR` allocation has its user range filled with
    /// [`crate::guestmem::DIRTY_HEAP_FILL_BYTE`] by `crate::execmem`'s
    /// alloc handlers.
    ///
    /// Deliberately independent of [`Runtime::enable_heap_sanitizer`]
    /// and of the shadow map: this one *changes guest-visible
    /// behaviour* rather than observing it, so it is useful on its own
    /// as a bug-shaker (with no shadow map and no slowdown), and
    /// folding it into `--sanitize` would cost that mode its property
    /// of never perturbing the program it watches.
    pub fn enable_dirty_heap(&mut self) {
        self.heap
            .set_dirty_fill(Some(crate::guestmem::DIRTY_HEAP_FILL_BYTE));
    }

    /// Keeps the `--uae-debug` port ([`crate::uaedebug`]) out of the
    /// guest heap: removes its few bytes from the free list so no
    /// allocation can cover an address whose stores would be diverted
    /// to the port. A no-op `Ok` when the port lies wholly outside this
    /// run's RAM (nothing can be allocated there). `Err` -- with a
    /// message for the user -- if the range is already in use: it sits
    /// inside the loaded program or the guest stack (a `--stack`/
    /// `--ram` combination that puts RAM that high, e.g. `--stack 8M`
    /// with the default 16 MiB).
    ///
    /// Call right after [`Runtime::new`], before the guest allocates
    /// (and, for overlay programs, before `load_top_level_program`).
    pub fn reserve_uae_debug_port(&mut self) -> Result<(), String> {
        use crate::uaedebug::{DEBUG_SPRINTF_ADDRESS, DEBUG_SPRINTF_SIZE};
        if !self.heap.is_ram(DEBUG_SPRINTF_ADDRESS)
            || u64::from(DEBUG_SPRINTF_ADDRESS) >= self.mem.len() as u64
        {
            return Ok(());
        }
        if self
            .heap
            .reserve_range(DEBUG_SPRINTF_ADDRESS, DEBUG_SPRINTF_SIZE)
        {
            Ok(())
        } else {
            Err(format!(
                "the UAE debug port at {DEBUG_SPRINTF_ADDRESS:#x} falls inside the loaded \
                 program or the guest stack; use a larger --ram or a smaller --stack"
            ))
        }
    }

    /// Plants the `--uae-debug` uaelib trap
    /// ([`crate::uaelibdebug`]): reserves the stub's two bytes out of
    /// the guest heap, writes an A-line opcode there and binds it to the
    /// mode-86 handler writing to `sink`. `Ok(true)` if planted;
    /// `Ok(false)` if the run's RAM doesn't reach the address (nothing is
    /// planted; the caller warns); `Err` if the program image or stack
    /// already covers it.
    ///
    /// Call right after [`Runtime::new`], before the guest allocates.
    pub fn enable_uaelib_debug(
        &mut self,
        sink: Box<dyn crate::uaedebug::DebugSink>,
    ) -> Result<bool, String> {
        use crate::uaelibdebug::{UAELIB_ADDRESS, handler, reserve};
        let mapped = self
            .mem
            .is_mapped(UAELIB_ADDRESS, crate::uaelibdebug::UAELIB_STUB_SIZE);
        if !reserve(&mut self.heap, mapped)? {
            return Ok(false);
        }
        self.table.register_fixed_slot_named(
            UAELIB_SLOT,
            "uaelib",
            "UaeDbgLog",
            handler::<C>(sink),
        );
        self.mem.write_u16(UAELIB_ADDRESS, 0xA000 | UAELIB_SLOT);
        Ok(true)
    }

    /// Keeps the `--emu68-debug` port's one byte
    /// ([`crate::emu68debug`]) out of the guest heap. Only reachable
    /// with a 32-bit CPU and a `--ram` above ~3.5 GiB; otherwise the
    /// address is beyond RAM and this is a no-op `Ok`. `Err` if the byte
    /// is already in use (the stack or program image covers it).
    pub fn reserve_emu68_debug_port(&mut self) -> Result<(), String> {
        use crate::emu68debug::EMU68_DEBUG_ADDRESS;
        if !self.heap.is_ram(EMU68_DEBUG_ADDRESS)
            || u64::from(EMU68_DEBUG_ADDRESS) >= self.mem.len() as u64
        {
            return Ok(());
        }
        if self.heap.reserve_range(EMU68_DEBUG_ADDRESS, 1) {
            Ok(())
        } else {
            Err(format!(
                "the Emu68 debug port at {EMU68_DEBUG_ADDRESS:#x} falls inside the loaded \
                 program or the guest stack; use a larger --ram or a smaller --stack"
            ))
        }
    }

    pub fn enable_heap_sanitizer(&mut self) {
        self.heap
            .set_redzone_size(crate::guestmem::DEFAULT_REDZONE_SIZE);
        self.heap
            .set_quarantine_budget(crate::guestmem::DEFAULT_QUARANTINE_BUDGET);
    }

    /// Direct access to guest memory (e.g. for tests that want to inspect
    /// state after a run).
    /// Mutable access to guest memory. Narrower in practice than
    /// [`Runtime::memory`]: it exists so a caller can install a
    /// [`crate::sanitize::ShadowMap`] (or otherwise prepare memory) on
    /// an already-built `Runtime`, which the CLI does before `run` and
    /// which tests need in order to exercise the sanitizer at all.
    pub fn memory_mut(&mut self) -> &mut C::Memory {
        &mut self.mem
    }

    /// Adds a test-only device to the registry `Runtime::new` built, as
    /// a device module's `register_*` function does (see
    /// [`crate::execio::register_device`]).
    #[cfg(test)]
    pub(crate) fn register_device_for_test(&mut self, driver: crate::execio::DeviceDriver<C>) {
        crate::execio::register_device(&mut self.table, &mut self.mem, &mut self.devices, driver);
    }

    pub fn memory(&self) -> &C::Memory {
        &self.mem
    }

    /// Names a PC that is in a program, library or device `LoadSeg` loaded
    /// (not the main program, which has its own [`crate::loader::LoadResult`]):
    /// see [`crate::dosseg::ImageLocation`].
    pub fn locate_image_pc(&self, pc: u32) -> Option<crate::dosseg::ImageLocation> {
        self.dos.locate_image_pc(pc)
    }

    /// The CPU, for a debugger to read the registers of a stopped guest.
    pub fn cpu(&self) -> &C {
        &self.cpu
    }

    /// Mutable access to the CPU, for a debugger to change the registers
    /// of a stopped guest.
    pub fn cpu_mut(&mut self) -> &mut C {
        &mut self.cpu
    }

    /// Forgets that the last [`Self::run_debug`] returned a
    /// [`DebugStop::Breakpoint`], so the next call compares its start
    /// address normally. For a caller that ran the guest to an address
    /// with a breakpoint of its own before handing it to a debugger.
    pub fn forget_breakpoint_stop(&mut self) {
        self.stopped_at_breakpoint = None;
    }

    /// The libraries loaded from disk so far, sorted by name, each with
    /// the address and size of its segments' contents in hunk order, for
    /// a debugger to locate a library's code and data.
    pub fn loaded_library_segments(&self) -> Vec<(String, Vec<(u32, u32)>)> {
        let mut libraries: Vec<_> = self
            .registry
            .loaded
            .iter()
            .map(|(name, library)| {
                let segments = self
                    .seglist_allocations(library.seglist_bptr)
                    .map(|(alloc, size)| {
                        let header = crate::dosseg::SEG_HEADER_SIZE;
                        (alloc + header, size.saturating_sub(header))
                    })
                    .collect();
                (name.clone(), segments)
            })
            .collect();
        libraries.sort();
        libraries
    }

    /// The address and size of each allocation of the segment list at
    /// `seglist_bptr` as recorded by the loader, header included.
    fn seglist_allocations(&self, seglist_bptr: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.dos
            .seglists
            .get(&seglist_bptr)
            .into_iter()
            .flatten()
            .filter_map(|&alloc| {
                self.heap
                    .size_of_live_alloc(alloc)
                    .map(|size| (alloc, size))
            })
    }

    /// The address of the faulting instruction of a run that ended in
    /// `error`, for a debugger to show: the program counter is already
    /// past an instruction that trapped.
    pub fn failure_pc(&self, error: &RuntimeError) -> u32 {
        match error {
            RuntimeError::UnexpectedStop { pc, .. } | RuntimeError::LimitReached { pc, .. } => *pc,
            // Raised while handling a trap: a library's vector, mostly.
            RuntimeError::Dispatch(_) => self.trap_pc,
        }
    }

    /// The guest's accumulated emulated cycle count, and the clock rate
    /// it was counted at in Hz -- `None` unless the run was configured
    /// with a clock rate (`--clock-mhz`, see
    /// [`crate::backend::M68kCpu::set_clock_mhz`]), since no cycle count
    /// exists at all on the default `run_batch` execution path.
    ///
    /// Exists so the CLI can report the measurement at exit. Without it
    /// a cycle count is only reachable *indirectly*, by the guest itself
    /// calling `ReadEClock` and printing its own elapsed time -- which
    /// works for an instrumented benchmark but leaves an uninstrumented
    /// binary unmeasurable, the gap this closes (`vamos -v` has reported
    /// a `total cycles:` line for its own runs all along).
    ///
    /// Reports the *top-level* run's cycles only. A nested `System()`/
    /// `Execute()` child builds its own CPU with its own counter from
    /// `0` (see the CLI's nested-run closure), so its cycles are not
    /// included here -- the same boundary `ReadEClock` already reports
    /// across.
    pub fn emulated_cycles(&self) -> Option<(u64, f64)> {
        self.cpu
            .clock_hz()
            .map(|hz| (self.cpu.emulated_cycles(), hz))
    }

    /// Instructions retired, and guest-CPU bus reads and writes, over the
    /// same span [`Runtime::emulated_cycles`] reports -- `None` under the
    /// same condition, since without a cycle count beside them these have
    /// no denominator and, worse, the access counts are incomplete on the
    /// default path (the JIT's `fast_mem` pointer bypasses the
    /// `AddressBus` methods that count them; see
    /// [`crate::memory::FlatMemory::access_counts`]).
    ///
    /// Together with the cycle count these make a run's memory intensity
    /// self-evident, which matters because this runtime bills no bus wait
    /// states: its emulated time is close to real hardware for
    /// arithmetic-bound code and very optimistic for bus-bound code, and
    /// accesses per instruction is the cheapest available indicator of
    /// which a given workload is.
    pub fn emulated_instruction_and_access_counts(&self) -> Option<(u64, u64, u64)> {
        self.cpu.clock_hz()?;
        let (reads, writes) = self.mem.bus_access_counts();
        Some((self.cpu.emulated_instructions(), reads, writes))
    }

    /// What `--mem-wait`'s modeled data cache observed (issue #148) --
    /// modeled data cache (issue #148), or `None` when no model is
    /// installed. Reported next to the cycle count because the hit rate
    /// is what says *why* a run cost what it did: the same loop over a
    /// working set that fits the cache and one that doesn't differ in
    /// nothing else.
    pub fn mem_timing_counts(&self) -> Option<crate::memory::MemTimingCounts> {
        self.mem.mem_timing_counts()
    }

    /// Native library-handler dispatch counts (`("library/handler",
    /// count)`, descending) and the total bytes `CopyMem`/`CopyMemQuick`
    /// were asked to copy, over the same top-level-run-only span as
    /// [`Runtime::emulated_cycles`] -- and `None` under the same
    /// condition, because the numbers exist to be read *against* a cycle
    /// count: native handlers run in zero emulated cycles (issue #109),
    /// so these are the measure of how much of a cycle-counted run's
    /// work the cycle count cannot see. Found necessary in the wild:
    /// AmigaPorts/m68k-amigaos-gcc#89 benchmarked GCC codegen patches on
    /// real hardware vs volamos and saw a memcpy benchmark improve 5% on
    /// hardware but 49% here, with no way to tell from volamos's own
    /// output that the copies had vanished into a zero-cycle native
    /// handler.
    pub fn native_call_counts(&self) -> Option<(Vec<(String, u64)>, u64)> {
        self.cpu.clock_hz()?;
        Some((self.table.call_counts(), self.table.copy_mem_bytes()))
    }

    /// Starts collecting an execution profile (`--profile`, `--coverage`):
    /// see [`crate::profile`]. Call it once the program's entry point is
    /// set, since that is where the profile's outermost code is taken to
    /// begin.
    pub fn enable_profile(&mut self, sample_period: Option<u64>) {
        self.cpu.enable_profile(sample_period);
    }

    /// The profile [`Self::enable_profile`] collected, ending collection;
    /// `None` if it was not enabled.
    pub fn take_profile(&mut self) -> Option<crate::profile::Profiler> {
        self.cpu.take_profile()
    }

    /// How many calls each library handler serviced, as `(library/function,
    /// calls)` sorted most first, whether or not `--clock-mhz` is on
    /// ([`Self::native_call_counts`] is that one's).
    pub fn library_call_counts(&self) -> Vec<(String, u64)> {
        self.table.call_counts()
    }

    /// Whether the running task has a `tc_Launch` to call
    /// ([`LAUNCH_TICK`]) and none is in progress.
    fn running_task_wants_launch(&self) -> bool {
        // The flag first: almost no task has one, and this runs at every call.
        self.mem.read_u8(self.task + exectask::TC_FLAGS) & exectask::TF_LAUNCH != 0
            && self.mem.read_u32(self.task + exectask::TC_LAUNCH_OFFSET) != 0
            && self.tasks.launch_in_flight().is_none()
            && !self.tasks.switch_hook_in_flight()
    }

    /// Whether the running task is in supervisor mode (issue #422): inside a
    /// `Supervisor()` routine, an exception handler, a `tc_Launch` hook. Real
    /// exec never switches a task out of supervisor mode (its interrupt exit
    /// only dispatches from user mode), so neither is done here.
    fn in_supervisor_mode(&self) -> bool {
        self.cpu.sr() & 0x2000 != 0
    }

    /// Whether it is time to call the running task's `tc_Launch` as if exec
    /// had interrupted and resumed it ([`LAUNCH_TICK`]).
    fn launch_is_due(&self) -> bool {
        self.launch_poll.is_some_and(|due| self.timers.now() >= due)
            && self.running_task_wants_launch()
            && !self.continuations.has_pending_for(self.task)
    }

    /// Calls the running task's `tc_Launch` as exec's dispatcher would on
    /// resuming it after an interruption ([`LAUNCH_TICK`]): the task is in
    /// user mode (the caller checked), and resumes where it is, with the
    /// registers it has.
    fn relaunch_running_task(&mut self) {
        let tc_launch = self.mem.read_u32(self.task + exectask::TC_LAUNCH_OFFSET);
        let snapshot = crate::cpu::capture(&self.cpu);
        // exec's dispatcher ran to resume the task.
        count_dispatch(&mut self.mem);
        crate::execlaunch::enter_tc_launch(
            &mut self.cpu,
            &mut self.mem,
            &mut self.tasks,
            self.task,
            &snapshot,
            tc_launch,
        );
    }

    /// Test hook: puts the CPU in supervisor mode on the stack the task is
    /// using, for a guest that exercises privileged instructions directly
    /// instead of through `Supervisor()`: tasks start in user mode.
    #[cfg(test)]
    pub(crate) fn start_in_supervisor_mode(&mut self) {
        let sp = self.cpu.address_register(AddressRegister(7));
        self.cpu.set_sr(self.cpu.sr() | 0x2000);
        self.cpu.set_address_register(AddressRegister(7), sp);
    }

    /// Test hook: [`LAUNCH_TICK`] shortened.
    #[cfg(test)]
    pub(crate) fn set_launch_tick(&mut self, tick: std::time::Duration) {
        self.launch_tick = tick;
    }

    /// Test hook: whether a `tc_Launch` call (or any switch hook) is in
    /// flight.
    #[cfg(test)]
    pub(crate) fn launch_in_flight(&self) -> bool {
        self.tasks.launch_in_flight().is_some() || self.tasks.switch_hook_in_flight()
    }

    /// Ends the `tc_Launch` call in flight if the task has left supervisor
    /// mode since it started (issue #615): `ixemul`'s signal delivery
    /// leaves `tc_Launch` by an `RTE` to the handler, in user mode, and never
    /// returns to the stubs that would end it. exec's dispatcher is done by
    /// then, so a task running its handler can be switched out like any
    /// other. See [`crate::execlaunch`]'s "Limits".
    fn settle_launch(&mut self) {
        if self.tasks.launch_in_flight().is_some() && self.cpu.sr() & 0x2000 == 0 {
            self.tasks.end_launch();
        }
    }

    /// Applies a switch [`TaskScheduler::block_current_on_signal`]/
    /// [`TaskScheduler::yield_to_ready`]/[`TaskScheduler::
    /// terminate_current`] has already decided on (issue #121), honoring
    /// the outgoing task's `tc_Switch` first if it asked for one (issue
    /// #237, `TF_SWITCH` in `tc_Flags`): real hardware runs it, in the
    /// outgoing task's own identity, before the task actually loses the
    /// CPU. If there's one to run, it goes through [`ContinuationStack::
    /// trampoline_now`] -- a real guest subroutine that may itself make
    /// further library calls -- and the rest of the switch (the register
    /// restore, and the incoming task's `tc_Launch` if *it* asked for
    /// one) happens from that trampoline's own continuation once
    /// `tc_Switch` returns, not here. With no `tc_Switch` to run, the
    /// rest happens immediately, synchronously, exactly as before issue
    /// #237 existed.
    ///
    /// Panics if there's no pending restore, which would mean a
    /// `TaskScheduler` switch method reported success (or `yield_to_ready`
    /// returned `true`) without actually recording one to apply -- a
    /// `TaskScheduler` bug, not a reachable runtime condition.
    fn apply_pending_task_switch(&mut self) -> Result<(), RuntimeError> {
        // Real exec has one supervisor stack and never switches a task out of
        // supervisor mode: a `Wait` or yield made from a `Supervisor()`
        // routine or an exception handler is refused, loudly (issue #422).
        // Another task entering supervisor mode would use the stack this
        // one's frames are on.
        if self.in_supervisor_mode() && !self.tasks.is_exiting() {
            return Err(RuntimeError::UnexpectedStop {
                reason: "a task blocked or yielded in supervisor mode (inside a \
                         Supervisor() routine or an exception handler), where exec \
                         never switches tasks"
                    .to_string(),
                pc: self.cpu.pc(),
            });
        }
        // A new task gets a fresh quantum.
        self.quantum_end = None;
        let pending = self
            .tasks
            .take_pending_restore()
            .expect("a task switch was signaled without a pending restore to apply");

        let outgoing = self.task;
        // An exited task's struct is already freed and its `tc_Switch`
        // already ran (exectask's exit path): nothing to read or call.
        let outgoing_flags = if self.tasks.is_exiting() {
            0
        } else {
            self.mem.read_u8(outgoing + exectask::TC_FLAGS)
        };
        if outgoing_flags & exectask::TF_SWITCH != 0 {
            let tc_switch = self.mem.read_u32(outgoing + exectask::TC_SWITCH_OFFSET);
            if tc_switch != 0 {
                // See `TaskScheduler::switch_hook_active`'s doc: without
                // this, the outgoing task's `tc_Switch` itself calling
                // something that blocks/yields (`Wait`, or `Permit`
                // after `Forbid`+`SFB_SAR`) would re-read this same
                // still-set `TF_SWITCH` and re-enter `tc_Switch` a
                // second time, mid-flight.
                self.tasks.begin_switch_hook();
                self.continuations.set_owner(outgoing);
                self.continuations.trampoline_now(
                    &mut self.cpu,
                    &mut self.mem,
                    tc_switch,
                    move |ctx| {
                        ctx.tasks.end_switch_hook();
                        commit_task_switch(
                            ctx.cpu,
                            ctx.mem,
                            ctx.tasks,
                            ctx.continuations,
                            ctx.dos,
                            pending,
                        );
                        Ok(())
                    },
                );
                return Ok(());
            }
        }
        commit_task_switch(
            &mut self.cpu,
            &mut self.mem,
            &mut self.tasks,
            &mut self.continuations,
            &mut self.dos,
            pending,
        );
        Ok(())
    }

    /// Exec's trap handler, for an exception that reached the entry stub
    /// of vector `vec_num` (see [`TRAP_ENTRY_STUBS_ADDR`]): pushes the
    /// vector number onto the frame the CPU left, and resumes at the
    /// running task's `tc_TrapCode`, or at `ExecBase.TaskTrapCode` if it
    /// is NULL, as AROS's `M68KExceptionAction` falls back. For an
    /// exception in supervisor mode, AmigaOS shows an alert instead
    /// (8000 0023 for `trap #3` in a `Supervisor()` function); here it
    /// resumes at [`DEFAULT_TRAP_CODE_ADDR`], which stops the run.
    fn enter_trap_code(&mut self, vec_num: u32) {
        let sp = self
            .cpu
            .address_register(AddressRegister(7))
            .wrapping_sub(4);
        self.cpu.set_address_register(AddressRegister(7), sp);
        self.mem.write_u32(sp, vec_num);
        // A 68000 bus or address error frame has the SR after the access
        // details.
        let group0 = matches!(
            vec_num,
            m68k::core::exceptions::vector::BUS_ERROR
                | m68k::core::exceptions::vector::ADDRESS_ERROR
        );
        let m68000 = self.cpu.cpu_type() == crate::backend::CpuType::M68000;
        let sr = self
            .mem
            .read_u16(sp.wrapping_add(if m68000 && group0 { 12 } else { 4 }));
        let trap_code = if sr & 0x2000 != 0 {
            DEFAULT_TRAP_CODE_ADDR
        } else {
            match self.mem.read_u32(self.task + exectask::TC_TRAPCODE) {
                0 => self
                    .mem
                    .read_u32(EXEC_LIBRARY_BASE + EXEC_BASE_TASKTRAPCODE_OFFSET),
                trap_code => trap_code,
            }
        };
        // A program that cleared TaskTrapCode as well would crash real
        // exec; here it gets the default's report rather than a run
        // through address 0.
        self.cpu.set_pc(match trap_code {
            0 => DEFAULT_TRAP_CODE_ADDR,
            trap_code => trap_code,
        });
    }

    /// The report for a stop at [`DEFAULT_TRAP_CODE_ADDR`], exec's default
    /// trap code, and the address of the instruction that trapped, from
    /// the exception number on top of the stack and the frame under it.
    /// That address is the frame's PC except: in a format $2 frame, whose
    /// PC is the next instruction and whose added longword is the one that
    /// trapped (`CHK`, `TRAPV`, divide by zero and trace on the 68020 on), or the
    /// faulting address for an address error on a 68040 or 68060; for
    /// `TRAP #n`, the one-word instruction before the frame's PC; in a
    /// 68000 address or bus error frame, where the PC is at offset 10 and
    /// past the instruction, whose opcode the frame keeps instead; and
    /// for vectors 49-55, whose instruction FPIAR holds (for 49-54 the
    /// floating-point instruction that took the exception the previous one
    /// left pending). On a 68000 or 68010 the frame of `CHK`, `TRAPV` and
    /// divide by zero has only the next instruction, and the report says
    /// so, as it is the address returned. `None`
    /// when the stack holds no exception number with a frame of its vector
    /// (a guest jumped to it).
    fn trap_code_report(&self) -> Option<TrapReport> {
        use crate::backend::CpuType;
        use m68k::core::exceptions::vector;

        let sp = self.cpu.address_register(AddressRegister(7));
        let vec_num = self.mem.read_u32(sp);
        if !(2..64).contains(&vec_num) {
            return None;
        }
        let frame = sp.wrapping_add(4);
        let cpu_type = self.cpu.cpu_type();
        let m68000 = cpu_type == CpuType::M68000;
        // The format nibble of a 68010-on frame; a 68000's has none.
        let format = if m68000 {
            None
        } else {
            Some(self.mem.read_u16(frame.wrapping_add(6)) >> 12)
        };
        let fault = matches!(vec_num, vector::BUS_ERROR | vector::ADDRESS_ERROR);
        // On a 68010 or later the frame names its own vector: anything
        // else on the stack is not an exception the stubs delivered.
        let frame_size = match format {
            None => {
                if fault {
                    14
                } else {
                    6
                }
            }
            Some(format) => {
                let vector_offset = self.mem.read_u16(frame.wrapping_add(6)) & 0x0FFF;
                if u32::from(vector_offset) != vec_num * 4 {
                    return None;
                }
                exception_frame_size(format)?
            }
        };
        // The SR the instruction ran with: a 68000 group 0 frame has it at
        // offset 8, after the access details.
        let sr = self
            .mem
            .read_u16(frame.wrapping_add(if m68000 && fault { 8 } else { 0 }));

        // The name, and for an arithmetic exception its FPCR enable bits:
        // the enable byte is FPCR bits 15-8, BSUN, SNAN, OPERR, OVFL, UNFL,
        // DZ, INEX2, INEX1, the last two sharing vector 49 (MC68881/
        // MC68882UM 6.1; the `m68k` crate's `fpu_enabled_exception` takes
        // them in that order). Names of 2-15 and 56-58 after M68000PRM
        // table B-1.
        let trap_name;
        let (what, enable_mask) = match vec_num {
            vector::BUS_ERROR => ("bus error", 0),
            vector::ADDRESS_ERROR => ("address error", 0),
            vector::ILLEGAL_INSTRUCTION => ("illegal instruction", 0),
            vector::ZERO_DIVIDE => ("integer divide by zero", 0),
            vector::CHK => ("CHK out of bounds", 0),
            vector::TRAPV => ("TRAPV overflow", 0),
            vector::PRIVILEGE_VIOLATION => ("privilege violation", 0),
            vector::TRACE => ("trace", 0),
            vector::LINE_1010 => ("line 1010 emulator", 0),
            vector::LINE_1111 => ("unimplemented FPU instruction", 0),
            vector::FORMAT_ERROR => ("format error", 0),
            vector::UNINITIALIZED_INTERRUPT => ("uninitialized interrupt", 0),
            vector::TRAP_BASE..=47 => {
                trap_name = format!("TRAP #{}", vec_num - vector::TRAP_BASE);
                (trap_name.as_str(), 0)
            }
            vector::FP_BSUN => ("floating-point branch or set on unordered", 0x8000),
            vector::FP_INEX => ("floating-point inexact result", 0x0300),
            vector::FP_DZ => ("floating-point divide by zero", 0x0400),
            vector::FP_UNFL => ("floating-point underflow", 0x0800),
            vector::FP_OPERR => ("floating-point operand error", 0x2000),
            vector::FP_OVFL => ("floating-point overflow", 0x1000),
            vector::FP_SNAN => ("floating-point signaling NaN", 0x4000),
            vector::FP_UNSUPP_DATA_TYPE => ("unimplemented FPU operand data type", 0),
            vector::MMU_CONFIGURATION_ERROR => ("MMU configuration error", 0),
            vector::MMU_ILLEGAL_OPERATION_ERROR => ("MMU illegal operation", 0),
            vector::MMU_ACCESS_LEVEL_VIOLATION_ERROR => ("MMU access level violation", 0),
            vector::FP_UNIMPLEMENTED_EA => ("unimplemented FPU addressing mode", 0),
            vector::UNIMPLEMENTED_INTEGER => ("unimplemented integer instruction", 0),
            _ => ("reserved exception", 0),
        };
        let arithmetic = (vector::FP_BSUN..=vector::FP_SNAN).contains(&vec_num);
        // An arithmetic exception other than BSUN is taken by the next
        // floating-point instruction, so FPIAR has the one that raised it.
        // BSUN is the conditional instruction's own, and the frame's PC
        // restarts it; FPIAR is still the last arithmetic instruction's
        // (MC68881/MC68882UM 6.1.1).
        let fpiar_names_it =
            (arithmetic && vec_num != vector::FP_BSUN) || vec_num == vector::FP_UNSUPP_DATA_TYPE;
        // The vectors whose frame PC is the next instruction. `TRAP #n`'s
        // frame is format $0 on every CPU, but the instruction is one word.
        let trap = (vector::TRAP_BASE..=47).contains(&vec_num);
        let after = matches!(
            vec_num,
            vector::ZERO_DIVIDE | vector::CHK | vector::TRAPV | vector::TRACE
        );
        let frame_pc = self
            .mem
            .read_u32(frame.wrapping_add(if m68000 && fault { 10 } else { 2 }));
        let mut next_only = false;
        let fpu_vector = matches!(
            vec_num,
            vector::LINE_1111 | vector::FP_BSUN
                ..=vector::FP_UNSUPP_DATA_TYPE | vector::FP_UNIMPLEMENTED_EA
        );
        let pc = if fpiar_names_it || (format == Some(2) && fpu_vector) {
            self.cpu.fpiar()
        } else if format == Some(2) && after {
            self.mem.read_u32(frame.wrapping_add(8))
        } else if trap {
            frame_pc.wrapping_sub(2)
        } else {
            next_only = after;
            frame_pc
        };
        // The address a bus or address error faulted on, where the frame
        // has it (the `m68k` crate's frame builders; M68000PRM 6.3).
        let fault_address = match (fault, m68000, format) {
            (false, ..) => None,
            (true, true, _) => Some(2),
            (true, false, Some(0x2 | 0x4)) => Some(8),
            (true, false, Some(0x7)) => Some(20),
            (true, false, Some(0x8)) => Some(10),
            (true, false, Some(0xA | 0xB)) => Some(16),
            _ => None,
        }
        .map(|offset| self.mem.read_u32(frame.wrapping_add(offset)));

        // the second word too: it tells FPU instructions apart
        let (op0, op1) = (self.mem.read_u16(pc), self.mem.read_u16(pc.wrapping_add(2)));

        // a Line-F opcode for another coprocessor than the FPU (ID 1)
        if vec_num == vector::LINE_1111 && op0 & 0x0E00 != 0x0200 {
            return Some(TrapReport {
                reason: format!("FLine {{ opcode: {op0} }}"),
                pc,
                stacked: 4 + frame_size,
                sr,
            });
        }

        let cpu = format!("{cpu_type:?}")
            .trim_start_matches('M')
            .to_ascii_lowercase();
        // without an FPU, every FPU instruction takes vector 11
        let no_fpu = vec_num == vector::LINE_1111 && !self.cpu.has_fpu();
        let mut reason = if no_fpu {
            format!(
                "{op0:04x} {op1:04x}: FPU instruction on {cpu} with no FPU (exception vector {vec_num})"
            )
        } else if next_only {
            format!(
                "{what} on {cpu} (exception vector {vec_num}), raised by the instruction before \
                 {pc:#010x}"
            )
        } else if m68000 && fault {
            // The group 0 frame keeps the opcode word, while its PC is 2
            // to 10 bytes past the instruction, depending on how far the
            // 68000 had got (the `m68k` crate's `group0_stacked_pc_68000`).
            let ir = self.mem.read_u16(frame.wrapping_add(6));
            format!(
                "{ir:04x}: {what} on {cpu} (exception vector {vec_num}), by the instruction 2 \
                 to 10 bytes before {pc:#010x}"
            )
        } else {
            format!("{op0:04x} {op1:04x}: {what} on {cpu} (exception vector {vec_num})")
        };
        if let Some(address) = fault_address {
            reason.push_str(&format!(", accessing {address:#010x}"));
        }
        let supervisor = sr & 0x2000 != 0;
        if supervisor {
            reason.push_str(", in supervisor mode");
        }
        // An arithmetic exception whose FPCR enable bit is set is the
        // program's own. One whose bit is clear is an overflow or underflow
        // a 68040 or 68060 takes for the package, or one the program
        // disabled after raising it (a 6888x holds it for the next
        // instruction): the FPCR is read now, not when it was raised.
        let fpcr = self.cpu.fpu_state().map_or(0, |state| state.fpcr);
        let package = matches!(
            cpu_type,
            CpuType::M68040 | CpuType::M68EC040 | CpuType::M68LC040 | CpuType::M68060
        );
        let unimplemented = matches!(
            vec_num,
            vector::LINE_1111
                | vector::FP_UNFL
                | vector::FP_OVFL
                | vector::FP_UNSUPP_DATA_TYPE
                | vector::FP_UNIMPLEMENTED_EA
                | vector::UNIMPLEMENTED_INTEGER
        );
        if arithmetic && supervisor && fpcr & enable_mask != 0 {
            // Not the user-mode arm's "has no trap handler for it": in
            // supervisor mode [`Self::enter_trap_code`] is not reached
            // whether the program installed a trap code or not, so the
            // hint names that first, and then the reason a trap code is
            // usually the thing raising it.
            reason.push_str(&format!(
                "\nhint: the program enabled this exception in the FPCR (${fpcr:04x}); an \
                 exception raised in supervisor mode never reaches the trap code, and a trap \
                 code must clear a pending exception before executing an FPU instruction itself"
            ));
        } else if arithmetic && fpcr & enable_mask != 0 {
            reason.push_str(&format!(
                "\nhint: the program enabled this exception in the FPCR (${fpcr:04x}) \
                 and has no trap handler for it"
            ));
        } else if unimplemented && !no_fpu && package && self.cpu.fpsp_data() {
            reason.push_str(
                "\nhint: the CPU lacks this instruction, which --fpsp=data leaves trapping; \
                 --fpsp emulates it",
            );
        } else if unimplemented && !no_fpu && package && !self.cpu.fpsp_emulate() {
            reason.push_str("\nhint: --fpsp adds trap handlers equivalent to 680x0.library");
        }
        Some(TrapReport {
            reason,
            pc,
            stacked: 4 + frame_size,
            sr,
        })
    }

    /// Runs the guest program to completion, writing anything it prints
    /// (currently just `PutStr` output) to `out`. If `trace` is set, it's
    /// called once per dispatched library call (for `--verbose` logging)
    /// before the call's result is applied.
    ///
    /// Returns the guest's exit code (the value of `D0` when it reached
    /// the exit sentinel) on success.
    pub fn run(
        &mut self,
        out: &mut dyn Write,
        trace: Option<&mut dyn FnMut(&TraceEvent)>,
    ) -> Result<i32, RuntimeError> {
        match self.run_until_stop(out, trace, None)? {
            DebugStop::Exited(code) => Ok(code),
            stop => Err(RuntimeError::UnexpectedStop {
                reason: format!("the CPU reported a debugger's stop ({stop:?}) to a run with none"),
                pc: self.cpu.pc(),
            }),
        }
    }

    /// Runs the guest program for a debugger: like [`Runtime::run`], but
    /// also stops on the conditions in `limits` (see [`DebugLimits`]).
    ///
    /// Call it again to resume from a [`DebugStop::Breakpoint`], a
    /// [`DebugStop::BudgetExhausted`] or a [`DebugStop::Violation`] (whose
    /// next instruction is still compared against the breakpoints, as it
    /// has not executed). After a `Breakpoint`, the
    /// instruction under it executes even if the breakpoint is still
    /// set, so the call makes progress, unless the caller has changed
    /// the program counter since. Any other start address is compared
    /// against the breakpoints: one on the program's entry point stops
    /// the first call. A budget of `1` is a single step.
    ///
    /// An `Err` leaves the registers and memory in the state of the
    /// failure, for the debugger to show.
    pub fn run_debug(
        &mut self,
        out: &mut dyn Write,
        trace: Option<&mut dyn FnMut(&TraceEvent)>,
        limits: &mut DebugLimits<'_>,
    ) -> Result<DebugStop, RuntimeError> {
        self.run_until_stop(out, trace, Some(limits))
    }

    fn run_until_stop(
        &mut self,
        out: &mut dyn Write,
        mut trace: Option<&mut dyn FnMut(&TraceEvent)>,
        mut debug: Option<&mut DebugLimits<'_>>,
    ) -> Result<DebugStop, RuntimeError> {
        use crate::cpu::WatchStart;
        self.tasks.set_debugged(debug.is_some());
        if let Some(shadow) = self.mem.shadow_mut() {
            shadow.set_stop_on_new_site(debug.is_some());
        }
        if debug.is_none() {
            self.stub_violation = None;
        }
        // A budget of 0 runs nothing and keeps the resume state: the next
        // call still gets past a breakpoint it stopped at. On a runtime
        // stub it runs the stub's trap, which is not a guest instruction.
        if let Some(limits) = &debug
            && limits.budget == 0
            && !is_runtime_stub(self.cpu.pc())
        {
            let pc = self.cpu.pc();
            if self.stopped_at_breakpoint != Some(pc) {
                // The caller has changed the program counter since: a
                // return to that address stops there again.
                self.stopped_at_breakpoint = None;
                if self.parked_retry != Some(pc) && limits.breakpoints.contains(&pc) {
                    self.stopped_at_breakpoint = Some(pc);
                    return Ok(DebugStop::Breakpoint { pc });
                }
            }
            return Ok(DebugStop::BudgetExhausted);
        }
        // The `WatchStart` of the next `Cpu::run_watched` call.
        let pc = self.cpu.pc();
        let past_a_breakpoint = self.stopped_at_breakpoint.take() == Some(pc);
        // Cleared even if it is for another address: a run that starts
        // elsewhere abandons that retry.
        let calling_again = self.parked_retry.take() == Some(pc);
        let mut start = if past_a_breakpoint || calling_again {
            WatchStart::Resume
        } else {
            WatchStart::Fresh
        };
        let mut handled_trap = false;
        // How many new-site violations were pending when the runtime began
        // to service the trap just handled: the ones it recorded after
        // are dropped. `None` when the trap was the guest's own exception,
        // taken through its vector, whose violations are the instruction's.
        let mut queued_before_trap: Option<usize> = None;
        // Set while the budget holds one extra instruction, added to run
        // a stub's trap and removed once the trap has run. A budget of 0
        // gets here only on a stub.
        let mut stub_credit = false;
        if let Some(limits) = debug.as_deref_mut()
            && limits.budget == 0
        {
            stub_credit = true;
            limits.budget = 1;
        }
        loop {
            // Issue #237: `self.tasks.commit()` (inside `apply_pending_
            // task_switch`/its `tc_Switch`-deferred continuation) is the
            // only place `TaskScheduler::current()` actually changes,
            // which can happen partway through a trampolined `tc_Switch`/
            // `tc_Launch` call -- i.e. partway through *this* loop, not
            // only at its top. Resyncing here, every iteration, means
            // `self.task` is always correct by the time anything below
            // uses it, however a switch got here.
            self.task = self.tasks.current();
            // What guest code walking `TaskReady`/`TaskWait` would see.
            self.tasks.sync_exec_lists(
                &mut self.mem,
                EXEC_LIBRARY_BASE + EXEC_BASE_TASKREADY_OFFSET,
                EXEC_LIBRARY_BASE + EXEC_BASE_TASKWAIT_OFFSET,
            );
            let stop = match &mut debug {
                None => {
                    // Issue #461: the earliest pending timer request or
                    // `Delay` deadline is the one event that can make a
                    // task ready while another spins without calling
                    // the system, and a ready task of equal or higher
                    // priority gets the CPU when the running task's
                    // quantum ends; stop at whichever comes first and
                    // look (see `StopReason::Preempted`'s arm below).
                    // Not under the debugger, whose single steps are
                    // its own.
                    let mut deadline = self.timers.earliest_deadline();
                    if self.tasks.has_ready_rival(&self.mem) {
                        let end = *self
                            .quantum_end
                            .get_or_insert_with(|| self.timers.now() + QUANTUM);
                        deadline = Some(deadline.map_or(end, |d| d.min(end)));
                    } else {
                        self.quantum_end = None;
                    }
                    // A host break (SIGINT) is folded at traps; a task
                    // that spins while the main task waits for it never
                    // traps, so poll the flag too while there is more
                    // than one task.
                    if self.host_break_folding && self.tasks.has_others() {
                        let now = self.timers.now();
                        let poll = *self
                            .host_break_poll
                            .get_or_insert_with(|| now + HOST_BREAK_POLL);
                        let poll = if poll <= now {
                            let next = now + HOST_BREAK_POLL;
                            self.host_break_poll = Some(next);
                            next
                        } else {
                            poll
                        };
                        deadline = Some(deadline.map_or(poll, |d| d.min(poll)));
                    } else {
                        self.host_break_poll = None;
                    }
                    // A task with a `tc_Launch` (`ixemul`'s signal
                    // delivery) is called on resuming after every
                    // interruption on a real machine, and a running one is
                    // interrupted about ten times a second even with
                    // nothing else of its own running (measured on
                    // Kickstart 3.1): `LAUNCH_TICK`.
                    //
                    // Armed only while a launch could be made (user mode, no
                    // trampolined call of guest code in progress): a
                    // deadline left in the past would stop the CPU at every
                    // batch for as long as a `Supervisor()` routine ran.
                    if self.running_task_wants_launch()
                        && !self.in_supervisor_mode()
                        && !self.continuations.has_pending_for(self.task)
                    {
                        let due = *self
                            .launch_poll
                            .get_or_insert_with(|| self.timers.now() + self.launch_tick);
                        deadline = Some(deadline.map_or(due, |d| d.min(due)));
                    } else {
                        self.launch_poll = None;
                    }
                    self.cpu.set_preempt_deadline(deadline);
                    self.cpu.run(&mut self.mem)
                }
                Some(limits) => {
                    // The trap handling below ends by setting the program
                    // counter (a library call's return, a task switch, an
                    // exception vector), which retires the trapping
                    // instruction. The exception is a retried call: its
                    // vector is the resume address, the call has not
                    // completed, and its breakpoint was already reported.
                    if handled_trap {
                        // A stub's trap is not a guest instruction, and
                        // is not counted.
                        let stub = is_runtime_stub(self.trap_pc);
                        start = if self.tasks.take_retry(self.task, self.cpu.pc()) {
                            WatchStart::Resume
                        } else if stub {
                            WatchStart::Fresh
                        } else {
                            WatchStart::AfterTrap
                        };
                    }
                    // A library call's own accesses (a `GetProgramName`
                    // into a buffer too small for it) are only in the
                    // report at exit: dropped here, they cannot stop the
                    // next instruction, which did not make them.
                    if let Some(len) = queued_before_trap.take()
                        && let Some(shadow) = self.mem.shadow()
                    {
                        shadow.truncate_new_sites(len);
                    }
                    // An instruction's violation held while its stub's
                    // trap ran (see `stub_violation`).
                    if !is_runtime_stub(self.cpu.pc())
                        && let Some(violation) = self.stub_violation.take()
                    {
                        return Ok(DebugStop::Violation(violation));
                    }
                    // Past the deadline, grant only the budget needed to
                    // count the trapping instruction (if it is counted)
                    // and compare the address: no guest instruction runs.
                    let late = handled_trap
                        && limits
                            .deadline
                            .is_some_and(|deadline| Instant::now() >= deadline);
                    let granted = match (late, start) {
                        (false, _) => limits.budget,
                        (true, WatchStart::AfterTrap) => limits.budget.min(1),
                        (true, _) => 0,
                    };
                    // No preemption under the debugger: `run_watched` goes
                    // through the same batch loop, so a deadline armed by
                    // an earlier undebugged run (`--gdbserver-nowait`
                    // attaching mid-run) would otherwise stop every step
                    // before its first instruction once it had passed.
                    self.cpu.set_preempt_deadline(None);
                    let mut left = granted;
                    let stop =
                        self.cpu
                            .run_watched(&mut self.mem, limits.breakpoints, &mut left, start);
                    limits.budget -= granted - left;
                    // A retry the budget did not reach stays pending: the
                    // next `run_debug` that starts there performs it.
                    let pc = self.cpu.pc();
                    if start == WatchStart::Resume && granted == 0 && !is_runtime_stub(pc) {
                        self.parked_retry = Some(pc);
                    }
                    stop
                }
            };
            handled_trap = true;
            match stop {
                StopReason::Step => unreachable!(
                    "Cpu::run only returns once execution stops (Trap or Halted), never Step"
                ),
                // The runtime's stubs are hidden from the debugger, which
                // can have a breakpoint on one: the return address of
                // `main`, or of a hook. The stub's trap runs, and the
                // breakpoint is not reported.
                StopReason::WatchedPc { pc } if is_runtime_stub(pc) => {
                    start = WatchStart::Resume;
                    handled_trap = false;
                    continue;
                }
                StopReason::WatchedPc { pc } => {
                    self.stopped_at_breakpoint = Some(pc);
                    return Ok(DebugStop::Breakpoint { pc });
                }
                StopReason::BudgetExhausted => {
                    // A step does not end on a stub either: the stub's
                    // trap runs as part of the same step.
                    let at_stub = is_runtime_stub(self.cpu.pc());
                    match &mut debug {
                        Some(limits) if at_stub => {
                            // A budget of `u64::MAX` was not exhausted:
                            // the deadline passed. It needs no extra
                            // instruction, and adding one would overflow.
                            stub_credit = limits.budget < u64::MAX;
                            limits.budget += u64::from(stub_credit);
                            start = WatchStart::Resume;
                            handled_trap = false;
                            continue;
                        }
                        _ => return Ok(DebugStop::BudgetExhausted),
                    }
                }
                StopReason::SanitizerViolation => {
                    // The CPU library's own code is left out of the report
                    // too (`exempt_cpu_library_from_sanitizer`).
                    if let Some(violation) = self.mem.shadow().and_then(|s| s.take_new_site())
                        && !self.in_cpu_library(violation.pc)
                    {
                        if !is_runtime_stub(self.cpu.pc()) {
                            return Ok(DebugStop::Violation(violation));
                        }
                        // Not on a stub, which is hidden from the
                        // debugger: the stop comes after its trap.
                        self.stub_violation = Some(violation);
                        handled_trap = false;
                        start = WatchStart::Resume;
                        continue;
                    }
                    // No violation is pending, so run on: the next
                    // instruction still has to be compared with the
                    // breakpoints.
                    handled_trap = false;
                    start = WatchStart::Fresh;
                    continue;
                }
                StopReason::Halted => {
                    return Err(RuntimeError::UnexpectedStop {
                        reason: "CPU halted".to_string(),
                        pc: self.cpu.pc(),
                    });
                }
                StopReason::PcOutOfBounds { pc } => {
                    return Err(RuntimeError::UnexpectedStop {
                        reason: "program counter ran off the end of guest memory \
                                 (likely a JSR/JMP through a bad address register)"
                            .to_string(),
                        pc,
                    });
                }
                StopReason::Preempted => {
                    // A timer came due or the quantum ended while the
                    // guest ran: complete what is due, and if a ready
                    // task outranks or ties the running one, it takes
                    // the CPU here -- real exec would have switched
                    // from the timer interrupt (a higher priority) or
                    // at the end of the quantum (an equal one). Real
                    // exec's interrupt scheduler only switches out of
                    // user mode, and so does this: a task runs in user
                    // mode (issue #422), so the S bit does say, and a
                    // `Supervisor()` routine or guest exception handler
                    // that spins past a deadline holds the CPU until it
                    // leaves supervisor mode (see
                    // `Runtime::in_supervisor_mode`). A software interrupt the completion queued (a
                    // `PA_SOFTINT` reply port) runs at the next library
                    // call, as one queued by any other host-side
                    // completion does.
                    self.settle_launch();
                    self.timers.fire_due(&mut self.mem, &mut self.tasks);
                    if self.host_break_folding {
                        exectask::fold_pending_host_break(&mut self.mem, &mut self.tasks);
                    }
                    let quantum_over = self.quantum_end.is_some_and(|end| self.timers.now() >= end);
                    // Not out of supervisor mode, as real exec does not
                    // dispatch from there (a `Supervisor()` routine, an
                    // exception handler): the stop is just one more soon.
                    let supervisor = self.in_supervisor_mode();
                    if quantum_over {
                        self.quantum_end = None;
                    }
                    if !supervisor
                        && self.tasks.preempt_if_ready_outranks_or_ties(
                            &self.cpu,
                            &self.mem,
                            quantum_over,
                        )
                    {
                        self.apply_pending_task_switch()?;
                    } else if !supervisor && self.launch_is_due() {
                        self.launch_poll = None;
                        self.relaunch_running_task();
                    }
                    handled_trap = false;
                    continue;
                }
                StopReason::LimitReached(kind) => {
                    return Err(RuntimeError::LimitReached {
                        kind,
                        pc: self.cpu.pc(),
                        instructions: self
                            .run_limits
                            .used
                            .load(std::sync::atomic::Ordering::Relaxed),
                    });
                }
                StopReason::Trap(info) => {
                    self.settle_launch();
                    self.trap_pc = info.pc;
                    queued_before_trap = self.mem.shadow().map(|s| s.new_sites_len());
                    // The stub's trap has run: remove the extra
                    // instruction, before any return below.
                    if std::mem::take(&mut stub_credit)
                        && let Some(limits) = debug.as_deref_mut()
                    {
                        limits.budget -= 1;
                    }
                    if info.pc == EXIT_STUB_ADDR {
                        let code = self.cpu.data_register(DataRegister(0)) as i32;
                        return Ok(DebugStop::Exited(code));
                    }

                    let TrapKind::ALine { opcode } = info.kind else {
                        // Not our own library-dispatch convention (an
                        // F-line/illegal/BKPT/TRAP opcode the guest
                        // actually executed, e.g. real hardware feature
                        // detection code probing for an FPU). Try
                        // routing it through the guest's own exception
                        // vector table, matching what real 68000
                        // hardware would do -- see
                        // `Cpu::take_hardware_exception`'s doc comment.
                        // Only report a hard failure if the guest never
                        // installed a handler for it.
                        // An exception reached exec's trap entry stub
                        // for its vector: on to the task's trap code.
                        if let Some(vec_num) = trap_entry_vector(info.pc) {
                            self.enter_trap_code(vec_num);
                            queued_before_trap = None;
                            continue;
                        }
                        // The stubs' own ILLEGALs are not the guest's
                        // illegal instructions, whatever its vector 4
                        // holds.
                        if info.pc != DEFAULT_TRAP_CODE_ADDR
                            && self.cpu.take_hardware_exception(&mut self.mem, info.kind)
                        {
                            // The guest's own exception: a violation its
                            // frame makes is the instruction's.
                            queued_before_trap = None;
                            continue;
                        }
                        let report = (info.pc == DEFAULT_TRAP_CODE_ADDR)
                            .then(|| self.trap_code_report())
                            .flatten();
                        let (reason, pc) = match report {
                            Some(TrapReport {
                                reason,
                                pc,
                                stacked,
                                sr,
                            }) => {
                                // Unwound, so a debugger shown the
                                // instruction sees the stack and SR it ran
                                // with, not exec's frame: the frame popped
                                // off the supervisor stack first, then the
                                // status register back, which brings the
                                // task's own stack pointer with it if it
                                // ran in user mode.
                                let sp = self.cpu.address_register(AddressRegister(7));
                                self.cpu.set_address_register(
                                    AddressRegister(7),
                                    sp.wrapping_add(stacked),
                                );
                                self.cpu.set_sr(sr);
                                (reason, pc)
                            }
                            None => (format!("{:?}", info.kind), info.pc),
                        };
                        return Err(RuntimeError::UnexpectedStop { reason, pc });
                    };

                    // Fold in any pending host break (SIGINT/SIGTERM ->
                    // SIGBREAKF_CTRL_C) before dispatching -- cheap, and
                    // this is the only place a compute-bound guest
                    // program is ever interrupted; see crate::exectask's
                    // module docs for the polling-granularity caveat.
                    // Gated on the opt-in flag (see
                    // Self::enable_host_break_folding's doc, issue
                    // #210): PENDING_HOST_BREAK is a process-global
                    // static, so an unconditional fold here would let
                    // any Runtime -- including unrelated tests' own,
                    // running concurrently -- clobber another one's
                    // pending flag.
                    if self.host_break_folding {
                        exectask::fold_pending_host_break(&mut self.mem, &mut self.tasks);
                    }

                    // Stack-overflow check (Phase 3 stage 6): compare A7
                    // against the current task's tc_SPLower/tc_SPUpper,
                    // read fresh from guest memory so this is aware of
                    // any StackSwap the guest has performed. Same
                    // trap-dispatch-boundary granularity as the
                    // host-break poll above -- a guest program that
                    // overflows its stack and only touches memory
                    // (never calling a library function) won't be
                    // caught until its next library call, if any; see
                    // `Runtime::check_stack`'s doc.
                    let a7 = self.cpu.address_register(AddressRegister(7));
                    self.check_stack(a7)?;

                    // --stack-report (opt-in, see Self::enable_stack_report):
                    // same checkpoint as the overflow check just above, so
                    // this sees the same real-time tc_SPLower/tc_SPUpper
                    // (StackSwap-aware) picture that check already read.
                    if self.stack_report_enabled {
                        // On a stack of the program's own, that stack's block.
                        let (sp_lower, sp_upper) = match self.private_stacks.get(&self.task) {
                            Some(&block) => block,
                            None => (
                                self.mem.read_u32(self.task + exectask::TC_SPLOWER),
                                self.mem.read_u32(self.task + exectask::TC_SPUPPER),
                            ),
                        };
                        self.record_stack_usage(self.task, a7, sp_lower, sp_upper);
                    }

                    let mut call_detail = None;
                    self.continuations.set_owner(self.task);
                    let mut ctx = HandlerContext {
                        cpu: &mut self.cpu,
                        mem: &mut self.mem,
                        out,
                        heap: &mut self.heap,
                        registry: &mut self.registry,
                        pc: info.pc,
                        trap_pc: info.pc,
                        tasks: &mut self.tasks,
                        dos: &mut self.dos,
                        current_task: self.task,
                        call_detail: &mut call_detail,
                        continuations: &mut self.continuations,
                        bsdsocket: &mut self.bsdsocket,
                        intuition: &mut self.intuition,
                        timers: &mut self.timers,
                        devices: &self.devices,
                        disks: &mut self.disks,
                        cold_reboot: &mut self.cold_reboot,
                    };
                    let pushes_before = ctx.continuations.pushes;
                    let call_info = self.table.dispatch(opcode, &mut ctx)?;
                    // `Forbid`/`Permit`/`Disable`/`Enable` and the like
                    // change the nesting `ExecBase` shows.
                    sync_nest_counts(&mut *ctx.mem, &mut *ctx.tasks);
                    if let Some(trace) = trace.as_deref_mut() {
                        trace(&call_info);
                    }
                    // Issue #463: a message the call delivered to a
                    // `PA_SOFTINT` port (or a timer request it completed
                    // there) queued a software interrupt, which real exec
                    // runs before the call returns. Started here, as the
                    // call's own trampoline -- unless the handler already
                    // pushed one, is switching tasks, or was a
                    // `trampoline_now` continuation (a switch commit, which
                    // set `pc` itself and gets no epilogue to start one),
                    // in which case it waits for the next call that can.
                    // The calls that block run them before they do (see
                    // `crate::execint::retry_after_softints`).
                    if crate::execint::softints_pending(&ctx.tasks.softints)
                        && ctx.continuations.pushes == pushes_before
                        && !ctx.continuations.skip_epilogue
                        && !ctx.tasks.has_pending_switch()
                    {
                        crate::execint::run_pending_softints(&mut ctx)?;
                    }

                    // Issue #121: the handler just dispatched may have
                    // blocked its own task (`Wait` with nothing
                    // satisfied) and decided to switch to a different
                    // one -- `crate::taskswitch`'s module doc explains
                    // why that task's saved registers are already its
                    // correct resume state, so there is no generic
                    // epilogue to run for it at all. Checked via
                    // `has_pending_switch`, not `self.tasks.current() !=
                    // self.task` (issue #237): `current()` deliberately
                    // doesn't change until the switch is actually
                    // applied, which can be deferred behind the
                    // outgoing task's `tc_Switch`.
                    if self.tasks.has_pending_switch() {
                        self.apply_pending_task_switch()?;
                        continue;
                    }

                    // A continuation just ran that was pushed via
                    // `ContinuationStack::trampoline_now` (issue #237's
                    // task-switch commit after a `tc_Switch` call), or one
                    // of the `tc_Launch` stubs ([`crate::execlaunch`]) --
                    // it already set `pc`/`sp` to
                    // the exact correct resume state itself, so there is
                    // nothing left on the guest stack for the generic
                    // epilogue below to correctly pop. Unlike the check
                    // above, this is a `continuation_stub_handler`
                    // dispatch that already fully committed; see
                    // `ContinuationStack::skip_epilogue`'s doc.
                    if self.continuations.take_skip_epilogue() {
                        continue;
                    }
                    if self.continuations.is_overfull() {
                        return Err(RuntimeError::Dispatch(DispatchError::HandlerFailed {
                            library: "runtime".to_string(),
                            lvo: 0,
                            handler_name: "ContinuationStack".to_string(),
                            message: format!(
                                "more than {MAX_PENDING_CONTINUATIONS} calls the runtime made into \
                                 guest code are waiting to return: the program keeps resetting its \
                                 stack pointer without returning from them"
                            ),
                        }));
                    }

                    // Perform the RTS ourselves: pop the return address
                    // the guest's JSR pushed, and resume there.
                    let sp = self.cpu.address_register(AddressRegister(7));
                    let return_addr = self.mem.read_u32(sp);

                    // Tell the sanitizer's shadow call stack about this
                    // return, because no `RTS` instruction will ever
                    // execute for it (we are the return) and so
                    // `crate::backend`'s per-instruction hook never sees
                    // it. Without this the frame the guest's `JSR`
                    // pushed is never retired, and it sits at exactly
                    // the stack slot the next push will reuse -- the
                    // shadow call stack then compares that push against
                    // a long-dead library call's return address and
                    // reports corruption that never happened. Found via
                    // `fixtures/stacktest pushret`, which false-positived
                    // on the entirely legitimate
                    // `move.l #target,-(sp)` + `rts` computed-jump
                    // idiom purely because a `PutStr` had been called
                    // beforehand.
                    //
                    // Note this is not merely bookkeeping: routing the
                    // library-call return through the same check means a
                    // return address smashed *across* a library call is
                    // caught too.
                    // (Not for a call made from supervisor mode, whose stack
                    // is the supervisor stack, not the tracked one.)
                    if self.cpu.sr() & 0x2000 == 0
                        && let Some(shadow) = self.mem.shadow_mut()
                    {
                        shadow.check_return(sp, return_addr);
                    }
                    self.cpu
                        .set_address_register(AddressRegister(7), sp.wrapping_add(4));
                    self.cpu.set_pc(return_addr);

                    // Issue #121: a voluntary yield (`Permit` after
                    // `Forbid`+`SysFlags|=SFB_SAR`, or `SetTaskPri` to
                    // the task's own current priority) requested during
                    // dispatch, now that the library call it came from
                    // has genuinely completed (the epilogue just above
                    // is this task's real resume state, unlike the
                    // blocking case above). See `TaskScheduler::
                    // yield_requested`'s doc for why this has to happen
                    // here rather than inside the handler itself.
                    if self.tasks.take_yield_request() {
                        self.tasks.yield_to_ready(&self.cpu, &self.mem);
                        if self.tasks.has_pending_switch() {
                            self.apply_pending_task_switch()?;
                        }
                    }

                    // Issue #254: `SetTaskPri` requested a reschedule
                    // check (now that its own call has genuinely
                    // completed, for the same reason the yield check
                    // just above has to happen here) -- switch away
                    // only if the task's new priority no longer
                    // dominates the best ready task's. See
                    // `TaskScheduler::reschedule_if_outranked`'s doc.
                    if let Some(new_pri) = self.tasks.take_reschedule_request() {
                        self.tasks
                            .reschedule_if_outranked(&self.cpu, &self.mem, new_pri);
                        if self.tasks.has_pending_switch() {
                            self.apply_pending_task_switch()?;
                        }
                    }

                    // Issue #461: a timer-deadline preemption that found
                    // the task inside `Forbid()`/`Disable()` happens at
                    // the outermost `Permit()`/`Enable()` instead, as
                    // real exec's deferred `Schedule()` does.
                    if let Some(allow_tie) = self.tasks.take_deferred_preempt() {
                        self.tasks
                            .preempt_if_ready_outranks_or_ties(&self.cpu, &self.mem, allow_tie);
                        if self.tasks.has_pending_switch() {
                            self.apply_pending_task_switch()?;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{CpuType, M68kCpu};
    use crate::cpu::DataRegister;
    use crate::memory::FlatMemory;
    use crate::vfs::VfsConfig;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Test: the ExecBase frequency fields a guest reads straight from
    /// `SysBase` hold a consistent PAL machine (amitools#273 had the
    /// E-clock field at the wrong offset; here they were never written,
    /// so every one read 0 -- a divide-by-zero for a program deriving a
    /// frame rate from `VBlankFrequency`).
    #[test]
    fn execbase_frequency_fields_describe_a_pal_machine() {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, 0x4000, &[0x4E75u16]);
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: 0x4000,
                load_end: 0x4100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let m = rt.memory();
        assert_eq!(m.read_u8(EXEC_LIBRARY_BASE + 530), 50, "VBlankFrequency");
        assert_eq!(
            m.read_u8(EXEC_LIBRARY_BASE + 531),
            50,
            "PowerSupplyFrequency"
        );
        assert_eq!(
            m.read_u32(EXEC_LIBRARY_BASE + 568),
            709_379,
            "ex_EClockFrequency (NDK exec/execbase.h offset 568)"
        );
    }

    /// Test: the real libraries' `LibList` names survive intact next to
    /// the struct fields written above. The name strings used to live
    /// at `LibList + 14`, on top of ExecBase's PortList..SemaphoreList
    /// span, so `SemaphoreList`'s header overwrote the tail of
    /// "utility.library".
    /// Only a guest that never returns from what the runtime calls into it can
    /// pile up trampolined calls; past a (generous) cap that is an error, not
    /// host memory without end.
    #[test]
    fn a_continuation_stack_is_overfull_past_the_cap() {
        let mut stack = ContinuationStack::<crate::backend::M68kCpu>::new();
        for _ in 0..MAX_PENDING_CONTINUATIONS {
            stack.pending.push((false, 0, Box::new(|_| Ok(()))));
        }
        assert!(!stack.is_overfull(), "at the cap is allowed");
        stack.pending.push((false, 0, Box::new(|_| Ok(()))));
        assert!(stack.is_overfull());
    }

    #[test]
    fn execbase_liblist_names_are_not_clobbered_by_other_execbase_fields() {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, 0x4000, &[0x4E75u16]);
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: 0x4000,
                load_end: 0x4100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let m = rt.memory();
        for (base, want) in [
            (DOS_LIBRARY_BASE, "dos.library"),
            (EXEC_LIBRARY_BASE, "exec.library"),
            (UTILITY_LIBRARY_BASE, "utility.library"),
        ] {
            let name = m.read_u32(base + crate::execlist::LN_NAME);
            assert_eq!(crate::guestmem::read_c_string(m, name), want.as_bytes());
        }
    }

    /// Test: `Runtime::emulated_cycles` reports `None` unless a clock
    /// rate was configured, and the CPU's own accumulated count once one
    /// is -- the accessor the CLI's exit-time report is built on.
    ///
    /// The `None` half is the load-bearing one: on the default
    /// `run_batch` execution path no cycle count exists at all (m68k's
    /// `BatchResult` carries only an instruction count), so reporting
    /// `Some(0)` there would read as "this run took no time" rather than
    /// "this run was never counted".
    #[test]
    fn emulated_cycles_is_none_without_a_clock_rate_and_some_with_one() {
        let entry = 0x1000;
        // RTS immediately: this test is about the accessor's plumbing,
        // not about any particular cycle total.
        let words = [0x4E75u16];
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let config = StartConfig {
            entry,
            load_end: entry + (words.len() as u32) * 2 + 64,
            args: Vec::new(),
            ..StartConfig::default()
        };

        let rt = Runtime::new(M68kCpu::new(), mem, config);
        assert_eq!(
            rt.emulated_cycles(),
            None,
            "a run with no --clock-mhz has no cycle count to report"
        );

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut cpu = M68kCpu::new();
        cpu.set_clock_mhz(Some(25.0));
        let rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: entry + (words.len() as u32) * 2 + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let (cycles, clock_hz) = rt
            .emulated_cycles()
            .expect("a clock rate was configured, so a count must be reported");
        assert_eq!(clock_hz, 25_000_000.0, "the configured rate, in Hz");
        assert_eq!(cycles, 0, "nothing has run yet");
    }

    /// Test: `Runtime::stack_usage_report` reports `None` unless
    /// `--stack-report`-style tracking was enabled, and `Some` with the
    /// current task's real stack region's high-water mark once it is --
    /// the same `None`-unless-opted-in convention
    /// `emulated_cycles_is_none_without_a_clock_rate_and_some_with_one`
    /// already covers for `--clock-mhz`.
    #[test]
    fn stack_usage_report_is_none_unless_enabled_and_some_with_an_entry_once_it_is() {
        let entry = crate::backend::TRAP_TABLE_END;
        // move.l #EXEC_LIBRARY_BASE,a6; jsr -294(a6) [FindTask]; rts --
        // one real library call is enough to reach the trap-dispatch
        // checkpoint stack tracking hooks into; FindTask with A1 left at
        // its default 0 (NULL) is a harmless, side-effect-free choice.
        let words = [
            0x2C7Cu16,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
            0x4EAE,
            (-294i16) as u16,
            0x4E75,
        ];
        let load_end = entry + (words.len() as u32) * 2 + 64;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let task = rt.current_task();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            rt.stack_usage_report(),
            None,
            "a run without enable_stack_report has no tracking to report"
        );

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.enable_stack_report();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let entries = rt
            .stack_usage_report()
            .expect("enable_stack_report was called, so a report must exist");
        assert_eq!(
            entries.len(),
            1,
            "the main task only ever runs on its one stack region here"
        );
        let usage = entries[0];
        assert_eq!(usage.task, task);
        let sp_lower = rt.memory().read_u32(task + exectask::TC_SPLOWER);
        let sp_upper = rt.memory().read_u32(task + exectask::TC_SPUPPER);
        assert_eq!(usage.sp_lower, sp_lower);
        assert_eq!(usage.sp_upper, sp_upper);
        assert!(
            usage.min_a7_seen <= sp_upper && usage.min_a7_seen >= sp_lower,
            "the lowest A7 seen must still be within the stack's own bounds"
        );
        assert!(
            usage.bytes_used() > 0,
            "the JSR/RTS pair alone pushes a return address, so some stack must be in use \
             by the time the library call traps"
        );
        assert_eq!(usage.bytes_total(), sp_upper - sp_lower);
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dispatch-test-{tag}-{pid}-{n}"));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn vfs_over(root: &Path) -> Vfs {
        Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), root.to_path_buf())],
            assigns: vec![("LIBS".to_string(), vec!["SYS:libs".to_string()])],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    /// `FindTask`'s offset below the exec.library base.
    const LVO_FIND_TASK: u32 = 294;

    /// A runtime about to run, from [`TRAP_TABLE_END`]:
    /// `move.l #EXEC_LIBRARY_BASE,a6; jsr -294(a6); moveq #7,d0; rts`.
    /// `FindTask(NULL)` is the library call: it has no side effects.
    fn runtime_with_a_library_call() -> Runtime<M68kCpu> {
        runtime_with_program(&[
            0x2C7C,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
            0x4EAE,
            (-(LVO_FIND_TASK as i16)) as u16,
            0x7007,
            0x4E75,
        ])
    }

    /// Breakpoints and a budget, with no deadline.
    fn limits(breakpoints: &[u32], budget: u64) -> DebugLimits<'_> {
        DebugLimits {
            breakpoints,
            budget,
            deadline: None,
        }
    }

    /// Test: a deadline that has passed returns control after the next
    /// library call, with the budget far from used up, and never between
    /// two of the guest's own instructions. The budget is counted down in
    /// place.
    #[test]
    fn run_debug_returns_after_a_library_call_that_ends_past_the_deadline() {
        let mut rt = runtime_with_a_library_call();
        let mut out = Vec::new();
        let mut limits = DebugLimits {
            breakpoints: &[],
            budget: 1000,
            deadline: Some(Instant::now()),
        };

        let stop = rt.run_debug(&mut out, None, &mut limits);

        assert_eq!(stop, Ok(DebugStop::BudgetExhausted));
        assert_eq!(
            rt.cpu().pc(),
            TRAP_TABLE_END + 10,
            "at the library call's return address"
        );
        assert_eq!(limits.budget, 997, "the move, the jsr and the call");
        assert_eq!(
            rt.run_debug(&mut out, None, &mut limits),
            Ok(DebugStop::Exited(7))
        );
    }

    /// Test: past the deadline, a breakpoint on the library call's return
    /// address is still what the stop reports.
    #[test]
    fn run_debug_past_the_deadline_still_stops_at_a_breakpoint_on_the_return_address() {
        let mut rt = runtime_with_a_library_call();
        let after_call = TRAP_TABLE_END + 10;
        let mut out = Vec::new();
        let mut limits = DebugLimits {
            breakpoints: &[after_call],
            budget: 1000,
            deadline: Some(Instant::now()),
        };

        let stop = rt.run_debug(&mut out, None, &mut limits);

        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: after_call }));
    }

    /// Test: a preemption deadline left armed by an undebugged run (as
    /// when `--gdbserver-nowait` attaches mid-run) doesn't reach the
    /// debugger: once past, it used to stop every `run_watched` before
    /// its first instruction, and the step never ran. Run on a thread so
    /// that regression fails the test instead of hanging it.
    #[test]
    fn run_debug_ignores_a_preemption_deadline_left_by_an_undebugged_run() {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rt = runtime_with_a_library_call();
            rt.cpu_mut().set_preempt_deadline(Some(Instant::now()));
            let mut out = Vec::new();
            let stop = rt.run_debug(&mut out, None, &mut limits(&[], 1));
            let _ = done.send((stop, rt.cpu().pc()));
        });
        let (stop, pc) = result
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the step should not spin on the stale deadline");
        assert_eq!(stop, Ok(DebugStop::BudgetExhausted));
        assert_eq!(pc, TRAP_TABLE_END + 6, "one instruction ran");
    }

    /// Test: a budget of 0 runs nothing, and says so.
    #[test]
    fn run_debug_with_no_budget_runs_nothing() {
        let mut rt = runtime_with_a_library_call();
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[], 0));

        assert_eq!(stop, Ok(DebugStop::BudgetExhausted));
        assert_eq!(rt.cpu().pc(), TRAP_TABLE_END);
    }

    /// Test: on a runtime stub, a budget of 0 runs the stub's trap: here
    /// the exit stub's, which ends the program.
    #[test]
    fn run_debug_with_no_budget_runs_the_trap_of_a_stub() {
        let mut rt = runtime_with_a_library_call();
        let mut out = Vec::new();
        rt.cpu_mut().set_data_register(DataRegister(0), 7);
        rt.cpu_mut().set_pc(EXIT_STUB_ADDR);
        let mut limits = limits(&[], 0);

        let stop = rt.run_debug(&mut out, None, &mut limits);

        assert_eq!(stop, Ok(DebugStop::Exited(7)));
        assert_eq!(limits.budget, 0);
    }

    /// Test: a budget of one instruction single-steps, and a library call
    /// is one step: the `jsr` lands on the library's vector, and the next
    /// step runs the handler and comes back at the `jsr`'s return address.
    /// The last `rts` steps through the runtime's exit stub.
    #[test]
    fn run_debug_with_a_budget_of_one_single_steps_across_a_library_call() {
        let mut rt = runtime_with_a_library_call();
        let entry = TRAP_TABLE_END;
        let mut out = Vec::new();
        let mut step = |rt: &mut Runtime<M68kCpu>| {
            let stop = rt
                .run_debug(&mut out, None, &mut limits(&[], 1))
                .expect("step");
            (stop, rt.cpu().pc())
        };

        assert_eq!(step(&mut rt), (DebugStop::BudgetExhausted, entry + 6));
        assert_eq!(
            step(&mut rt),
            (
                DebugStop::BudgetExhausted,
                EXEC_LIBRARY_BASE - LVO_FIND_TASK
            )
        );
        let task = rt.current_task();
        assert_eq!(step(&mut rt), (DebugStop::BudgetExhausted, entry + 10));
        assert_eq!(
            rt.cpu().data_register(DataRegister(0)),
            task,
            "FindTask(NULL) must have run"
        );
        assert_eq!(step(&mut rt), (DebugStop::BudgetExhausted, entry + 12));
        assert_eq!(step(&mut rt).0, DebugStop::Exited(7));
    }

    /// Test: a breakpoint at a library call's return address stops there.
    /// No instruction jumps to that address (the runtime performs the
    /// return itself, after the handler), so the CPU's own comparison,
    /// which is made after each instruction, never sees it.
    #[test]
    fn run_debug_stops_at_a_breakpoint_on_a_library_call_return_address() {
        let mut rt = runtime_with_a_library_call();
        let after_call = TRAP_TABLE_END + 10;
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[after_call], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: after_call }));
        assert_eq!(rt.cpu().pc(), after_call);
        assert_eq!(
            rt.cpu().data_register(DataRegister(0)),
            rt.current_task(),
            "the moveq at the breakpoint must not have executed"
        );

        // Going on from the breakpoint runs the instruction under it.
        let stop = rt.run_debug(&mut out, None, &mut limits(&[after_call], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Exited(7)));
    }

    /// Test: a breakpoint inside straight-line guest code stops before its
    /// instruction, and the same runtime then runs to its normal exit.
    #[test]
    fn run_debug_stops_before_a_breakpoint_and_then_runs_to_exit() {
        let mut rt = runtime_with_a_library_call();
        let jsr = TRAP_TABLE_END + 6;
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[jsr], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: jsr }));
        assert_eq!(
            rt.cpu().address_register(AddressRegister(6)),
            EXEC_LIBRARY_BASE
        );

        assert_eq!(rt.run(&mut out, None), Ok(7));
    }

    /// Test: a breakpoint on the program's first instruction stops the
    /// first call, before anything has run, and going on from it runs
    /// the program.
    #[test]
    fn run_debug_stops_at_a_breakpoint_on_the_entry_point() {
        let mut rt = runtime_with_a_library_call();
        let entry = TRAP_TABLE_END;
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: entry }));
        assert_ne!(
            rt.cpu().address_register(AddressRegister(6)),
            EXEC_LIBRARY_BASE,
            "the move at the breakpoint must not have executed"
        );

        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Exited(7)));
    }

    /// Test: a call with no budget in between does not undo that: the
    /// next one still gets past the breakpoint.
    #[test]
    fn run_debug_gets_past_a_breakpoint_after_a_call_that_ran_nothing() {
        let mut rt = runtime_with_a_library_call();
        let jsr = TRAP_TABLE_END + 6;
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[jsr], u64::MAX));
        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: jsr }));
        let stop = rt.run_debug(&mut out, None, &mut limits(&[jsr], 0));
        assert_eq!(stop, Ok(DebugStop::BudgetExhausted));

        let stop = rt.run_debug(&mut out, None, &mut limits(&[jsr], u64::MAX));
        assert_eq!(stop, Ok(DebugStop::Exited(7)));
    }

    /// Test: the program's last instruction is counted like the others,
    /// whether the budget ends on it or not: the exit stub it returns to
    /// costs nothing, and leaves nothing behind in the budget.
    #[test]
    fn run_debug_counts_the_instruction_that_ends_the_program() {
        // The move, the jsr, the call, the moveq and the rts.
        for (budget, left) in [(5, 0), (6, 1)] {
            let mut rt = runtime_with_a_library_call();
            let mut out = Vec::new();
            let mut limits = limits(&[], budget);

            let stop = rt.run_debug(&mut out, None, &mut limits);

            assert_eq!(stop, Ok(DebugStop::Exited(7)));
            assert_eq!(limits.budget, left);
        }
    }

    /// Test: a breakpoint on the address `main` returns to, which is the
    /// runtime's exit stub, is not a stop: the program exits.
    #[test]
    fn run_debug_runs_through_a_breakpoint_on_a_stub() {
        let mut rt = runtime_with_a_library_call();
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[EXIT_STUB_ADDR], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Exited(7)));
    }

    /// Test: a caller that moves the program counter back onto a
    /// breakpoint it was stopped at is stopped there again: only going on
    /// from where the stop was reported runs the instruction under it.
    #[test]
    fn run_debug_stops_again_at_a_breakpoint_the_caller_jumped_back_to() {
        let mut rt = runtime_with_a_library_call();
        let entry = TRAP_TABLE_END;
        let jsr = entry + 6;
        let mut out = Vec::new();

        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry, jsr], u64::MAX));
        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: entry }));
        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry, jsr], u64::MAX));
        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: jsr }));

        rt.cpu_mut().set_pc(entry);
        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry, jsr], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: entry }));

        // So is one that it left, looked at with no budget, and came
        // back to.
        rt.cpu_mut().set_pc(jsr + 4);
        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry, jsr], 0));
        assert_eq!(stop, Ok(DebugStop::BudgetExhausted));
        rt.cpu_mut().set_pc(entry);
        let stop = rt.run_debug(&mut out, None, &mut limits(&[entry, jsr], u64::MAX));

        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: entry }));
    }

    /// Test: a library call that returns onto a library vector, because
    /// the guest pushed one as its return address, is a new call there: a
    /// breakpoint on the vector stops for it, and the call that returned
    /// is counted.
    #[test]
    fn run_debug_stops_at_a_vector_a_library_call_returns_to() {
        let vector = EXEC_LIBRARY_BASE - LVO_FIND_TASK;
        let mut rt = runtime_with_program(&[
            0x2C7C,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16, // movea.l #exec,a6
            0x486E,
            (-(LVO_FIND_TASK as i16)) as u16, // pea -294(a6)
            0x4EEE,
            (-(LVO_FIND_TASK as i16)) as u16, // jmp -294(a6)
        ]);
        let mut out = Vec::new();
        let breakpoints = [vector];
        let mut limits = limits(&breakpoints, 1000);

        // Reached by the jmp.
        let stop = rt.run_debug(&mut out, None, &mut limits);
        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: vector }));
        assert_eq!(limits.budget, 997, "the move, the pea and the jmp");

        // Reached again by the first call's return.
        let stop = rt.run_debug(&mut out, None, &mut limits);
        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: vector }));
        assert_eq!(limits.budget, 996, "the first call");

        // The second call returns to the exit stub.
        let stop = rt.run_debug(&mut out, None, &mut limits);
        assert!(matches!(stop, Ok(DebugStop::Exited(_))), "{stop:?}");
    }

    /// Issue #181 symptom 1: a denormal `double` round-tripped through an
    /// FPU register (`fmoved <mem>,%fp0` then `fmoved %fp0,<mem>`) came
    /// back as all-zero bytes -- the real 68881/Amiberry's 68040 FPU
    /// preserve it exactly. Traced to the `m68k` crate's FMOVE-to-double
    /// store path (`fpu_write_dest`'s `fmt == 5` case): fixed upstream in
    /// m68k 0.14.7 (`fpu: correct extended exponent and rounding
    /// behavior`, `fpu: round FMOVE to single, double and integer
    /// formats`, #185), which replaced a lossy `FloatX80::to_f64()`
    /// truncation with `softfloat::to_f64_bits`'s real
    /// denormalize-and-round path. Both bit patterns from the issue are
    /// checked: `0x00007ff0` (the smallest-magnitude case) and
    /// `0x000fffff_ffffffff` (the largest denormal double).
    #[test]
    fn fmove_d_register_round_trip_preserves_denormals_issue_181() {
        for (hi_in, lo_in) in [(0x0000_0000u32, 0x0000_7ff0u32), (0x000F_FFFF, 0xFFFF_FFFF)] {
            let entry = TRAP_TABLE_END;
            let src_addr = entry + 0x400;
            let dst_addr = entry + 0x500;
            let mut mem = FlatMemory::new(0x4_0000);
            // fmoved (src_addr).l,%fp0 ; fmoved %fp0,(dst_addr).l ; rts
            load_words(
                &mut mem,
                entry,
                &[
                    0xF239,
                    0x5400, // fmoved <abs.l>,%fp0
                    (src_addr >> 16) as u16,
                    src_addr as u16,
                    0xF239,
                    0x7400, // fmoved %fp0,<abs.l>
                    (dst_addr >> 16) as u16,
                    dst_addr as u16,
                    0x4E75, // rts
                ],
            );
            mem.write_u32(src_addr, hi_in);
            mem.write_u32(src_addr + 4, lo_in);
            // Poisoned with a non-matching pattern so a no-op FMOVE (the
            // pre-0.14.7 bug) can't accidentally read back as a pass.
            mem.write_u32(dst_addr, 0xFFFF_FFFF);
            mem.write_u32(dst_addr + 4, 0xFFFF_FFFF);

            let cpu = M68kCpu::with_config(crate::backend::CpuType::M68020, true);
            let mut rt = Runtime::new(
                cpu,
                mem,
                StartConfig {
                    entry,
                    load_end: entry + 0x600,
                    ..StartConfig::default()
                },
            );
            let mut out = Vec::new();
            rt.run(&mut out, None).expect("run should succeed");
            let hi_out = rt.memory().read_u32(dst_addr);
            let lo_out = rt.memory().read_u32(dst_addr + 4);
            assert_eq!(
                (hi_out, lo_out),
                (hi_in, lo_in),
                "denormal double {hi_in:08x}{lo_in:08x} must round-trip through fp0 unchanged"
            );
        }
    }

    /// Builds a runtime with a fresh CPU/memory and a program consisting
    /// only of `words`, loaded at `TRAP_TABLE_END`. Memory is sized
    /// generously (128 KiB) so the fixed 64 KiB stack region and a
    /// working heap both fit comfortably above the tiny test programs
    /// this helper loads (see `guestmem::STACK_SIZE`).
    fn runtime_with_program(words: &[u16]) -> Runtime<M68kCpu> {
        runtime_with_program_and_args(words, Vec::new())
    }

    /// As [`runtime_with_program`], but with explicit guest command-line
    /// arguments.
    fn runtime_with_program_and_args(words: &[u16], args: Vec<String>) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        // Comfortably past any test program's code + inline data.
        let load_end = entry + 0x100;
        Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args,
                ..StartConfig::default()
            },
        )
    }

    /// Runs `PutStr(string_addr | 0xAB000000)` on a 68000 (24-bit bus)
    /// with the address mask `mask` set on guest memory, returning what
    /// the program printed. The string lives in plain guest RAM.
    fn put_str_through_tagged_pointer(mask: u32) -> String {
        let string_addr = TRAP_TABLE_END + 0x80;
        let tagged = string_addr | 0xAB00_0000;
        let words = [
            0x223C,
            (tagged >> 16) as u16,
            tagged as u16, // move.l #tagged,d1
            0x4EAE,
            0xFC4C, // jsr -948(a6)  (PutStr)
            0x4E75, // rts
        ];
        let mut rt = runtime_with_program(&words);
        let mem = rt.memory_mut();
        mem.set_address_mask(mask);
        for (i, b) in b"tagged ok\n\0".iter().enumerate() {
            mem.write_u8(string_addr + i as u32, *b);
        }
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        String::from_utf8(out).unwrap()
    }

    /// Issue #98's follow-up (#332): a 68000/68010 ignores the top byte of
    /// every address, so a pointer with stray high bits works for the real
    /// `dos.library` running on it (checked on an A500, Kickstart 3.2:
    /// `PutStr` of such a pointer prints the string). The native `PutStr`
    /// dereferences the pointer for the CPU and must see the same address.
    #[test]
    fn a_24_bit_cpus_native_handlers_ignore_the_top_byte_of_a_guest_pointer() {
        assert_eq!(put_str_through_tagged_pointer(0x00FF_FFFF), "tagged ok\n");
    }

    /// On a 32-bit CPU the top byte is a real address bit: the same pointer
    /// is somewhere else entirely, and nothing is printed.
    #[test]
    fn a_32_bit_cpus_native_handlers_keep_the_top_byte() {
        assert_eq!(put_str_through_tagged_pointer(u32::MAX), "");
    }

    // --- Tasks run in user mode, with a supervisor stack (issue #422) ---

    /// Real exec has one supervisor stack and never switches a task out of
    /// supervisor mode, so a blocking call made there is refused instead of
    /// letting another task run on the stack the first one's frames are on.
    #[test]
    fn a_task_that_blocks_in_supervisor_mode_is_refused() {
        let entry = TRAP_TABLE_END;
        let words = [
            0x2C7C,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16, // movea.l #EXEC,a6
            0x203C,
            0x0010,
            0x0000, // move.l #$100000,d0
            0x4EAE,
            0xFEC2, // jsr -318(a6): Wait
            RTS,
        ];
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        // Another task for it to switch to.
        let snapshot = crate::cpu::RegisterSnapshot {
            d: [0; 8],
            a: [0; 8],
            pc: entry,
            sr: 0,
            fpu: None,
        };
        rt.tasks.spawn_ready(0x7000, snapshot, 0x6000, 0x6800);
        rt.start_in_supervisor_mode();
        match rt.run(&mut Vec::new(), None) {
            Err(RuntimeError::UnexpectedStop { reason, .. }) => {
                assert!(reason.contains("supervisor mode"), "{reason}");
            }
            other => panic!("expected the switch to be refused, got {other:?}"),
        }
    }

    /// What `MOVE from SR` (allowed in user mode on a 68000) returns to a
    /// program that starts: a user-mode status register on the task's own
    /// stack, with exec's one supervisor stack behind it.
    #[test]
    fn a_program_starts_in_user_mode_with_the_supervisor_stack_behind_it() {
        // move.w sr,d0 ; andi.l #$2000,d0 ; rts
        let words = [0x40C0, 0x0280, 0x0000, 0x2000, RTS];
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        let task_sp = rt.cpu.address_register(AddressRegister(7));
        assert_eq!(rt.cpu.sr() & 0x2000, 0, "starts in user mode");
        // The supervisor stack is exec's own, away from the task's, and
        // holds nothing yet.
        let top = rt.tasks.supervisor_stack_top();
        assert!(top.abs_diff(task_sp) > 0x1000, "{top:#x} vs {task_sp:#x}");
        assert_eq!(
            rt.run(&mut Vec::new(), None).unwrap(),
            0,
            "the S bit was clear"
        );
    }

    /// A privileged instruction in user mode takes the privilege violation
    /// (vector 8) instead of running, as on a real machine.
    #[test]
    fn a_privileged_instruction_in_user_mode_is_a_privilege_violation() {
        // move.w #$2700,sr -- privileged on every 68k.
        let words = [0x46FC, 0x2700, RTS];
        for cpu_type in [CpuType::M68000, CpuType::M68020, CpuType::M68060] {
            match run_on(cpu_type, &words) {
                Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                    assert!(
                        reason.contains("privilege violation"),
                        "{cpu_type:?}: {reason}"
                    );
                    assert_eq!(pc, TRAP_TABLE_END, "{cpu_type:?}");
                }
                other => panic!("{cpu_type:?}: {other:?}"),
            }
        }
    }

    /// `Supervisor()` pushes its exception frame, and runs its routine, on the
    /// supervisor stack, with the caller's stack untouched; the `RTE` brings
    /// the caller back on its own. The frame holds the caller's own (user)
    /// `SR`, which is what `ixemul`'s `setrun()` reads to decide whether it
    /// may force a task switch (issue #615).
    #[test]
    fn supervisor_runs_its_routine_on_the_supervisor_stack_and_reports_the_callers_sr() {
        let entry = TRAP_TABLE_END;
        let out = entry + 0x300;
        let mut words = vec![
            0x2C7C,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16, // movea.l #EXEC,a6
            0x2A7C,
            0,
            0,      // movea.l #routine,a5 (patched)
            0x200F, // move.l sp,d0: the caller's stack pointer
            0x23C0,
            (out >> 16) as u16,
            out as u16, // move.l d0,out
            0x4EAE,
            0xFFE2, // jsr -30(a6): Supervisor
            0x200F, // move.l sp,d0: back on the caller's stack
            0x23C0,
            ((out + 4) >> 16) as u16,
            (out + 4) as u16, // move.l d0,out+4
            RTS,
        ];
        let routine = entry + words.len() as u32 * 2;
        words[4] = (routine >> 16) as u16;
        words[5] = routine as u16;
        words.extend_from_slice(&[
            0x200F, // move.l sp,d0: the supervisor stack
            0x23C0,
            ((out + 8) >> 16) as u16,
            (out + 8) as u16,
            0x4280, // clr.l d0
            0x302F,
            0x0000, // move.w (sp),d0: the frame's SR
            0x23C0,
            ((out + 12) >> 16) as u16,
            (out + 12) as u16,
            0x40C0, // move.w sr,d0: the routine's own SR
            0x0280,
            0,
            0xFFFF, // andi.l #$ffff,d0
            0x23C0,
            ((out + 16) >> 16) as u16,
            (out + 16) as u16,
            0x4E73, // rte
        ]);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: out + 0x40,
                ..StartConfig::default()
            },
        );
        let top = rt.tasks.supervisor_stack_top();
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let mem = rt.memory();
        let (caller_sp, after, in_routine) = (
            mem.read_u32(out),
            mem.read_u32(out + 4),
            mem.read_u32(out + 8),
        );
        assert_eq!(
            after, caller_sp,
            "the RTE brought the caller back on its own stack"
        );
        assert!(
            (top - 64..=top).contains(&in_routine),
            "the routine ran on the supervisor stack: {in_routine:#x} (top {top:#x})"
        );
        assert_eq!(
            mem.read_u32(out + 12),
            0,
            "the frame holds the caller's user-mode SR"
        );
        assert_eq!(
            mem.read_u32(out + 16) & 0x2000,
            0x2000,
            "the routine ran in supervisor mode"
        );
    }

    /// `ExecBase.IDNestCnt`/`TDNestCnt` are -1 outside `Forbid`/`Disable` and
    /// follow their nesting, as `ixemul`'s `setrun()` reads them (issue #615).
    #[test]
    fn exec_base_nest_counts_follow_forbid_and_disable() {
        let entry = TRAP_TABLE_END;
        let out = entry + 0x300;
        let mut words = vec![
            0x2C7C,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16, // movea.l #EXEC,a6
        ];
        // Copies TDNestCnt (295) and IDNestCnt (294) to out+slot and +1.
        let sample = |words: &mut Vec<u16>, slot: u32| {
            for (offset, byte) in [(295, 0), (294, 1)] {
                let to = out + slot + byte;
                // move.b offset(a6),to.l
                words.extend_from_slice(&[0x13EE, offset, (to >> 16) as u16, to as u16]);
            }
        };
        sample(&mut words, 0); // outside
        words.extend_from_slice(&[0x4EAE, 0xFF7C]); // Forbid: jsr -132(a6)
        sample(&mut words, 2); // in Forbid
        words.extend_from_slice(&[0x4EAE, 0xFF76]); // Permit: jsr -138(a6)
        words.extend_from_slice(&[0x4EAE, 0xFF88]); // Disable: jsr -120(a6)
        sample(&mut words, 4); // in Disable
        words.extend_from_slice(&[0x4EAE, 0xFF82]); // Enable: jsr -126(a6)
        sample(&mut words, 6); // outside again
        words.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: out + 0x40,
                ..StartConfig::default()
            },
        );
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let bytes: Vec<i8> = (0..8).map(|i| rt.memory().read_u8(out + i) as i8).collect();
        // (TDNestCnt, IDNestCnt) at each point.
        assert_eq!(bytes, [-1, -1, 0, -1, -1, 0, -1, -1]);
    }

    /// A call stack the sanitizer tracks survives a `Supervisor()` call:
    /// the routine runs on the supervisor stack, which is not the one it
    /// tracks, and its stack pointer and calls are not the program's
    /// (issue #422). A return address smashed after the call is still caught.
    #[test]
    fn the_sanitizers_call_stack_survives_a_supervisor_call() {
        let entry = TRAP_TABLE_END;
        let mut words = vec![
            0x6102, // bsr.s +2: call sub (return address recorded)
            RTS,
            // sub:
            0x2C7C,
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16, // movea.l #EXEC,a6
            0x2A7C,
            0,
            0, // movea.l #routine,a5 (patched)
            0x4EAE,
            0xFFE2, // jsr -30(a6): Supervisor
            0x2EBC,
            0xDEAD,
            0xBEE0, // move.l #$deadbee0,(sp): smash sub's return address
            RTS,
        ];
        let routine = entry + words.len() as u32 * 2;
        words[6] = (routine >> 16) as u16;
        words[7] = routine as u16;
        // The routine runs a few instructions of its own, on the supervisor
        // stack, before its RTE.
        words.extend_from_slice(&[0x4E71, 0x2017, 0x4E73]); // nop; move.l (sp),d0; rte
        let mut mem = FlatMemory::new(0x2_0000);
        mem.enable_sanitizer();
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        let _ = rt.run(&mut Vec::new(), None);
        assert!(
            rt.memory().shadow().unwrap().violation_count() >= 1,
            "the smashed return address is reported, though a Supervisor() call came between"
        );
    }

    #[test]
    fn pr_return_addr_footer_survives_sanitizer_below_sp_poisoning() {
        // Issues #178 and #279: reading the pr_ReturnAddr entry frame
        // (as a real ixemul.library or vbcc minres.o startup does)
        // must not be flagged by the sanitizer. Since #279 the frame
        // sits above the initial sp, outside begin_stack_tracking's
        // below-SP poisoned range; before it, it needed healing.
        let mut mem = FlatMemory::new(0x2_0000);
        mem.enable_sanitizer();
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[RTS]);
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let task = rt.current_task();
        // Reading pr_ReturnAddr itself, then the footer longword it
        // points at (what a real ixemul.library startup does) --
        // FlatMemory::read_u32 runs the sanitizer check as a side
        // effect, same as a guest instruction's read would.
        let pr_return_addr = rt.memory().read_u32(task + exectask::PR_RETURNADDR_OFFSET);
        let _ = rt.memory().read_u32(pr_return_addr);
        assert_eq!(
            rt.memory().shadow().unwrap().violation_count(),
            0,
            "reading the pr_ReturnAddr footer must not be a below-SP violation"
        );
    }

    #[test]
    fn m68060_no_fpu_fpu_instruction_repro_167() {
        // issue #167, second half: `--cpu 68060 --no-fpu` running a
        // program whose very first instruction is a real FPU opcode.
        // Empirical repro, run once *before* this issue's fix landed to
        // confirm the hand-derived mechanism in the PR description: the
        // run ended in `RuntimeError::Dispatch(DispatchError::
        // EmptyContinuationStack { pc: 0x000000c4 })` -- exactly the
        // reported "continuation stub trapped at 0x000000c4 with no
        // pending continuation" (the stub's address then; it is
        // CONTINUATION_STUB_ADDR, 0x104, now) -- confirming that the `m68k` crate's
        // internal `take_fp_disabled_060` jumps through vector 11's
        // slot (guest address 0x2C) directly (bypassing
        // `Cpu::take_hardware_exception` entirely), finds it genuinely
        // zero, sets PC to 0, and falls through the deliberately-zeroed
        // low-memory region until PC happens to land on
        // CONTINUATION_STUB_ADDR and executes it directly.
        //
        // After the fix, this asserts the intended clean outcome
        // instead: an attributable `RuntimeError::UnexpectedStop` for an
        // illegal instruction, from DEFAULT_TRAP_CODE_ADDR.
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        // A generic coprocessor-ID-1 F-line opcode -- same encoding
        // `crate::backend`'s own unit tests use to drive an FPU trap.
        load_words(&mut mem, entry, &[0xF200, 0x0000]);
        let load_end = entry + 0x100;
        let cpu = M68kCpu::with_config(CpuType::M68060, false);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end,
                ..StartConfig::default()
            },
        );
        // The fix under test: pre-seed vector 11's slot, exactly as
        // main.rs now does at every real Runtime construction site.

        let mut out = Vec::new();
        let result = rt.run(&mut out, None);

        match result {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                assert_eq!(pc, entry);
                assert_eq!(
                    reason,
                    "f200 0000: FPU instruction on 68060 with no FPU (exception vector 11)"
                );
            }
            other => panic!("expected a clean UnexpectedStop, got {other:?}"),
        }
    }

    #[test]
    fn exec_base_res_modules_is_a_terminated_array_not_null() {
        // C:Version walks ExecBase.ResModules (offset 300) with
        // `move.l (a2)+,d0` until it reads 0. A NULL pointer there made a
        // stock Workbench 3.1 command dereference address 0, which
        // --sanitize-lowmem rightly reported. It must be a real array
        // whose first entry is the terminator (volamos has no ROM
        // modules to list).
        let rt = runtime_with_program(&[0x4E75]);
        let array = rt
            .mem
            .read_u32(EXEC_LIBRARY_BASE + EXEC_BASE_RESMODULES_OFFSET);
        assert_eq!(array, RESMODULES_ARRAY_ADDR);
        assert_ne!(array, 0, "ResModules must not be NULL");
        assert_eq!(rt.mem.read_u32(array), 0, "the array must be terminated");
    }

    /// Guest address of vector 11's slot -- `m68k::core::exceptions::
    /// vector::LINE_1111 * 4`, computed the same way
    /// `install_trap_vectors`/`Cpu::
    /// take_hardware_exception` do, rather than hardcoded independently.
    fn vector_11_slot_addr() -> u32 {
        use m68k::core::exceptions::vector;
        vector::LINE_1111 * 4
    }

    #[test]
    fn exec_points_the_exception_vectors_at_its_trap_entry_stubs() {
        // Vectors 2-63 but the interrupt autovectors 24-31, as AROS's
        // M68KExceptionInit_10 sets them; the interrupts and the user
        // vectors stay zero. A guest that installs its own handler (the
        // FPU-probe idiom) overwrites the stub, as it would exec's.
        let rt = runtime_with_program(&[0x4E71]); // NOP, never run
        for vec_num in 2..64 {
            let slot = rt.mem.read_u32(vec_num * 4);
            if (24..=31).contains(&vec_num) {
                assert_eq!(slot, 0, "vector {vec_num}");
            } else {
                assert_eq!(
                    slot,
                    TRAP_ENTRY_STUBS_ADDR + 2 * vec_num,
                    "vector {vec_num}"
                );
                assert_eq!(rt.mem.read_u16(slot), 0x4AFC, "vector {vec_num}'s stub");
                assert_eq!(trap_entry_vector(slot), Some(vec_num));
            }
        }
        assert_eq!(rt.mem.read_u32(64 * 4), 0);
        assert_eq!(
            rt.mem
                .read_u32(EXEC_LIBRARY_BASE + EXEC_BASE_TASKTRAPCODE_OFFSET),
            DEFAULT_TRAP_CODE_ADDR
        );
        assert_eq!(
            rt.mem.read_u32(rt.current_task() + exectask::TC_TRAPCODE),
            DEFAULT_TRAP_CODE_ADDR
        );
    }

    /// Runs `words` as a guest on `cpu_type` with an FPU and no
    /// `--fpsp`, through the stub exactly as `main.rs` sets it
    /// up, and returns the `UnexpectedStop` reason and pc (issue #217).
    fn unhandled_fpu_trap_reason(cpu_type: CpuType, words: &[u16]) -> (String, u32) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        let mut cpu = M68kCpu::with_config(cpu_type, true);
        cpu.set_emulate_unimplemented_060(false);
        cpu.set_emulate_unimplemented_040(false);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        match rt.run(&mut Vec::new(), None) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => (reason, pc),
            other => panic!("expected an UnexpectedStop, got {other:?}"),
        }
    }

    #[test]
    fn unhandled_unimplemented_fsin_is_named_with_its_address_and_the_flag_to_use_217() {
        // issue #217's second half: it used to end in "continuation stub
        // trapped at 0x000000c4 ...". The NOP in front checks the
        // reported address is the FPU instruction's own (FPIAR), not the
        // program entry or the stacked next-instruction PC.
        let entry = TRAP_TABLE_END;
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            let (reason, pc) = unhandled_fpu_trap_reason(cpu_type, &[0x4E71, 0xF200, 0x000E]); // fsin.x fp0,fp0
            let cpu = format!("{cpu_type:?}")[1..].to_string();
            assert_eq!(
                reason,
                format!(
                    "f200 000e: unimplemented FPU instruction on {cpu} (exception vector 11)\n\
                     hint: --fpsp adds trap handlers equivalent to 680x0.library"
                )
            );
            assert_eq!(pc, entry + 2, "{cpu_type:?}: reported pc");
        }
    }

    #[test]
    fn unhandled_fintrz_is_trapped_and_named_on_a_68040_217() {
        // FINT/FINTRZ are 68040-FPSP instructions that are back in 68060
        // silicon (the m68k crate's fpu_040_traps_opmode vs
        // fpu_060_traps_opmode), so the same opcode traps on one and not
        // the other.
        let (reason, pc) = unhandled_fpu_trap_reason(CpuType::M68040, &[0xF200, 0x0003]); // fintrz.x fp0,fp0
        assert!(
            reason.starts_with(
                "f200 0003: unimplemented FPU instruction on 68040 (exception vector 11)"
            ),
            "{reason}"
        );
        assert_eq!(pc, TRAP_TABLE_END);
    }

    #[test]
    fn guest_vector_11_handler_beats_the_stub_for_an_unimplemented_fpu_op_on_a_68040_217() {
        // The stub is only a default: a guest that installs its own
        // Line-F handler (what 68040.library's FPSP does) must get the
        // exception, with the FPU trap's frame, not the diagnostic.
        let entry = TRAP_TABLE_END;
        let handler_addr = entry + 0x20;
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &[0xF200, 0x000E]); // fsin.x fp0,fp0
        load_words(&mut mem, handler_addr, &[0x7042, 0x4AFC]); // moveq #$42,d0 ; illegal
        let mut cpu = M68kCpu::with_config(CpuType::M68040, true);
        cpu.set_emulate_unimplemented_040(false);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        rt.mem.write_u32(vector_11_slot_addr(), handler_addr);
        match rt.run(&mut Vec::new(), None) {
            Err(RuntimeError::UnexpectedStop { pc, .. }) => assert_eq!(pc, handler_addr + 2),
            other => panic!("expected a stop in the guest's own handler, got {other:?}"),
        }
        assert_eq!(rt.cpu.data_register(DataRegister(0)), 0x42);
    }

    #[test]
    fn plain_line_f_trap_keeps_its_own_report_and_pc_on_a_68040_217() {
        // The stub makes vector 11 non-zero, so a Line-F opcode that is
        // *not* an FPU operation (coprocessor ID 0 here) no longer
        // reaches Cpu::take_hardware_exception's "no handler" decline.
        // It must still be reported as the FLine it is, at its own
        // address, not as the stub's ILLEGAL.
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            let (reason, pc) = unhandled_fpu_trap_reason(cpu_type, &[0x4E71, 0xF000, 0x0000]);
            assert_eq!(reason, "FLine { opcode: 61440 }", "{cpu_type:?}");
            assert_eq!(pc, TRAP_TABLE_END + 2, "{cpu_type:?}");
        }
    }

    #[test]
    fn fpsp_data_runs_a_denormal_operand_and_still_traps_fsin() {
        // FMOVE.D #<smallest denormal>,FP0, then ILLEGAL: with --fpsp=data
        // the run gets to the ILLEGAL, where a bare CPU stops on vector 55.
        // FSIN.X FP0,FP0 still stops, with the hint for --fpsp=data.
        let run = |cpu_type, words: &[u16]| {
            let entry = TRAP_TABLE_END;
            let mut mem = FlatMemory::new(0x2_0000);
            load_words(&mut mem, entry, words);
            let mut cpu = M68kCpu::with_config(cpu_type, true);
            cpu.set_emulate_unimplemented_060(false);
            cpu.set_emulate_unimplemented_040(false);
            cpu.set_emulate_data_traps(true);
            let mut rt = Runtime::new(
                cpu,
                mem,
                StartConfig {
                    entry,
                    load_end: entry + 0x100,
                    ..StartConfig::default()
                },
            );
            match rt.run(&mut Vec::new(), None) {
                Err(RuntimeError::UnexpectedStop { reason, pc }) => (reason, pc),
                other => panic!("expected an UnexpectedStop, got {other:?}"),
            }
        };
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            let (reason, pc) = run(cpu_type, &[0xF23C, 0x5400, 0, 0, 0, 1, 0x4AFC]);
            assert_eq!(pc, TRAP_TABLE_END + 12, "{cpu_type:?}: {reason}");
            assert!(
                reason.contains("illegal instruction"),
                "{cpu_type:?}: {reason}"
            );

            let (reason, _) = run(cpu_type, &[0xF200, 0x000E]); // fsin.x fp0,fp0
            let cpu = format!("{cpu_type:?}")[1..].to_string();
            assert_eq!(
                reason,
                format!(
                    "f200 000e: unimplemented FPU instruction on {cpu} (exception vector 11)\n\
                     hint: the CPU lacks this instruction, which --fpsp=data leaves trapping; \
                     --fpsp emulates it"
                )
            );
        }
    }

    #[test]
    fn fsin_runs_past_the_stub_with_fpsp_emulate() {
        // FSIN.X FP0,FP0, then ILLEGAL: the run stops at the ILLEGAL
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            let entry = TRAP_TABLE_END;
            let mut mem = FlatMemory::new(0x2_0000);
            load_words(&mut mem, entry, &[0xF200, 0x000E, 0x4AFC]);
            let mut cpu = M68kCpu::with_config(cpu_type, true);
            cpu.set_emulate_unimplemented_060(true);
            cpu.set_emulate_unimplemented_040(true);
            let mut rt = Runtime::new(
                cpu,
                mem,
                StartConfig {
                    entry,
                    load_end: entry + 0x100,
                    ..StartConfig::default()
                },
            );
            match rt.run(&mut Vec::new(), None) {
                Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                    assert_eq!(pc, entry + 4, "{cpu_type:?}: {reason}");
                    assert!(
                        reason.contains("illegal instruction"),
                        "{cpu_type:?}: {reason}"
                    );
                }
                other => panic!("{cpu_type:?}: expected the ILLEGAL's stop, got {other:?}"),
            }
        }
    }

    #[test]
    fn jump_to_the_stub_without_a_frame_keeps_the_illegal_report() {
        // JMP to the stub: no exception frame to describe
        let stub = DEFAULT_TRAP_CODE_ADDR;
        let (reason, pc) =
            unhandled_fpu_trap_reason(CpuType::M68040, &[0x4EF9, (stub >> 16) as u16, stub as u16]);
        assert!(reason.contains("Illegal"), "{reason}");
        assert_eq!(pc, stub);
    }

    /// LEA 8(PC),A0, then the FMOVE.X (A0),FP0 at +4, then NOP, then a
    /// denormal extended at +10: an unsupported data type, vector 55 in
    /// a format $0 frame whose PC is the next instruction.
    const FMOVE_DENORMAL: [u16; 11] = [
        0x41FA, 0x0008, 0xF210, 0x4800, 0x4E71, 0x0000, 0x0000, 0x0000, 0x0000, 0x0000, 0x0001,
    ];

    #[test]
    fn denormal_operand_is_reported_at_its_own_address() {
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            let (reason, pc) = unhandled_fpu_trap_reason(cpu_type, &FMOVE_DENORMAL);
            let cpu = format!("{cpu_type:?}")[1..].to_string();
            assert!(
                reason.starts_with(&format!(
                    "f210 4800: unimplemented FPU operand data type on {cpu} (exception vector 55)"
                )),
                "got {reason:?}"
            );
            assert_eq!(pc, TRAP_TABLE_END + 4, "{cpu_type:?}");
        }
    }

    /// LEA 14(PC),A0, FMOVE.X (A0),FP0, then FMUL.X FP0,FP0 at +8, then
    /// FNOP, then the extended `x` at +16: the product overflows (a large
    /// `x`) or underflows (a tiny one). Without the package's work the
    /// 68040 and 68060 take vector 53 or 51 whether or not the FPCR
    /// enables it, held for the FNOP, whose address the format $0 frame
    /// stacks; FPIAR has the FMUL's.
    fn fmul_square(exponent: u16) -> [u16; 14] {
        [
            0x41FA, 0x000E, // lea x(pc),a0
            0xF210, 0x4800, // fmove.x (a0),fp0
            0xF200, 0x0023, // fmul.x fp0,fp0
            0xF280, 0x0000, // fnop
            exponent, 0x0000, 0x8000, 0x0000, 0x0000, 0x0000, // x
        ]
    }

    #[test]
    fn overflow_and_underflow_are_reported_at_the_instruction_that_raised_them_556() {
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            let cpu = format!("{cpu_type:?}")[1..].to_string();
            for (exponent, what, vec_num) in [(0x7FF0, "overflow", 53), (0x000F, "underflow", 51)] {
                let (reason, pc) = unhandled_fpu_trap_reason(cpu_type, &fmul_square(exponent));
                assert!(
                    reason.starts_with(&format!(
                        "f200 0023: floating-point {what} on {cpu} (exception vector {vec_num})"
                    )),
                    "got {reason:?}"
                );
                assert!(reason.contains("--fpsp"), "{reason:?}");
                assert_eq!(pc, TRAP_TABLE_END + 8, "{cpu_type:?} {what}");
            }
        }
    }

    /// With `--fpsp` the package's work is done in the crate: a disabled
    /// overflow or underflow completes and the program runs on.
    #[test]
    fn overflow_and_underflow_complete_with_fpsp_556() {
        for cpu_type in [CpuType::M68040, CpuType::M68060] {
            for exponent in [0x7FF0, 0x000F] {
                let words = [
                    0x41FA, 0x0012, // lea x(pc),a0
                    0xF210, 0x4800, // fmove.x (a0),fp0
                    0xF200, 0x0023, // fmul.x fp0,fp0
                    0xF280, 0x0000, // fnop
                    0x7000, RTS, // moveq #0,d0; rts
                    exponent, 0x0000, 0x8000, 0x0000, 0x0000, 0x0000, // x
                ];
                let mut mem = FlatMemory::new(0x2_0000);
                let entry = TRAP_TABLE_END;
                load_words(&mut mem, entry, &words);
                let mut cpu = M68kCpu::with_config(cpu_type, true);
                cpu.set_emulate_unimplemented_060(true);
                cpu.set_emulate_unimplemented_040(true);
                let mut rt = Runtime::new(
                    cpu,
                    mem,
                    StartConfig {
                        entry,
                        load_end: entry + 0x100,
                        ..StartConfig::default()
                    },
                );
                let code = rt.run(&mut Vec::new(), None);
                assert!(
                    matches!(code, Ok(0)),
                    "{cpu_type:?} {exponent:#x}: {code:?}"
                );
            }
        }
    }

    /// Runs `words` on `cpu_type` with an FPU, with or without the
    /// package's work done in the crate (`--fpsp`), and returns the
    /// `UnexpectedStop` reason and pc.
    fn fpu_stop(cpu_type: CpuType, fpsp: bool, words: &[u16]) -> (String, u32) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        let mut cpu = M68kCpu::with_config(cpu_type, true);
        cpu.set_emulate_unimplemented_060(fpsp);
        cpu.set_emulate_unimplemented_040(fpsp);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        match rt.run(&mut Vec::new(), None) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => (reason, pc),
            other => panic!("{cpu_type:?}: expected an UnexpectedStop, got {other:?}"),
        }
    }

    /// `move.l #enable,d2; fmove.l d2,fpcr` (6 bytes, then 4), then
    /// `body`, then FNOP to take an exception the body left pending.
    fn with_fpcr(enable: u16, body: &[u16]) -> Vec<u16> {
        let mut words = vec![0x243C, 0, enable, 0xF202, 0x9000];
        words.extend_from_slice(body);
        words.extend_from_slice(&[0xF280, 0x0000]);
        words
    }

    /// Each arithmetic exception, enabled in the FPCR with no handler of
    /// the program's own, stops at the instruction that raised it, on every
    /// FPU: (FPCR enable bits, program body, the raising instruction's
    /// offset in the body, its two words, the name, the vector). Issue
    /// #560.
    #[test]
    fn an_enabled_fpu_exception_with_no_handler_is_named_560() {
        const SNAN: [u16; 6] = [0x7FFF, 0, 0xA000, 0, 0, 0];
        const QNAN: [u16; 6] = [0x7FFF, 0, 0xC000, 0, 0, 0];
        // lea x(pc),a0; fmove.x (a0),fp0; `second`; bra.w past x; x
        let load_then = |second: [u16; 2], operand: [u16; 6]| -> Vec<u16> {
            let mut body = vec![0x41FA, 0x000E, 0xF210, 0x4800];
            body.extend_from_slice(&second);
            body.extend_from_slice(&[0x6000, 0x000E]);
            body.extend_from_slice(&operand);
            body
        };
        let cases = [
            // moveq #1,d0; fmove.l d0,fp0; moveq #0,d1; fdiv.l d1,fp0
            (
                0x0400u16,
                vec![0x7001u16, 0xF200, 0x4000, 0x7200, 0xF201, 0x4020],
                8u32,
                "f201 4020",
                "divide by zero",
                50,
            ),
            // moveq #0,d0; fmove.l d0,fp0; fdiv.l d0,fp0: 0/0
            (
                0x2000,
                vec![0x7000, 0xF200, 0x4000, 0xF200, 0x4020],
                6,
                "f200 4020",
                "operand error",
                52,
            ),
            // moveq #1,d0; fmove.l d0,fp0; moveq #3,d1; fdiv.l d1,fp0
            (
                0x0200,
                vec![0x7001, 0xF200, 0x4000, 0x7603, 0xF203, 0x4020],
                8,
                "f203 4020",
                "inexact result",
                49,
            ),
            // fmove.x snan,fp0
            (
                0x4000,
                load_then([0x4E71, 0x4E71], SNAN),
                4,
                "f210 4800",
                "signaling NaN",
                54,
            ),
            // fmove.x qnan,fp0; fbgt.w (taken or not, the next word)
            (
                0x8000,
                load_then([0xF292, 0x0002], QNAN),
                8,
                "f292 0002",
                "branch or set on unordered",
                48,
            ),
        ];
        for cpu_type in [
            CpuType::M68020,
            CpuType::M68030,
            CpuType::M68040,
            CpuType::M68060,
        ] {
            let cpu = format!("{cpu_type:?}")[1..].to_string();
            for (enable, body, at, ops, what, vec_num) in &cases {
                let (reason, pc) = fpu_stop(cpu_type, true, &with_fpcr(*enable, body));
                assert!(
                    reason.starts_with(&format!(
                        "{ops}: floating-point {what} on {cpu} (exception vector {vec_num})"
                    )) && reason.contains("enabled this exception in the FPCR"),
                    "{cpu_type:?} {what}: got {reason:?}"
                );
                assert_eq!(pc, TRAP_TABLE_END + 10 + at, "{cpu_type:?} {what}");
            }
        }
    }

    /// Runs `words` on `cpu_type` (with an FPU, which a 68000 ignores).
    fn run_on(cpu_type: CpuType, words: &[u16]) -> Result<i32, RuntimeError> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        let mut rt = Runtime::new(
            M68kCpu::with_config(cpu_type, true),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        rt.run(&mut Vec::new(), None)
    }

    /// `FindTask(NULL)->tc_TrapCode = handler`, the handler at byte offset
    /// `handler` of the program (16 bytes).
    fn set_trap_code(handler: u16) -> [u16; 8] {
        [
            0x2C78,
            0x0004, // movea.l 4.w,a6
            0x93C9, // suba.l a1,a1
            0x4EAE,
            0xFEDA, // jsr FindTask(a6)
            0x2040, // movea.l d0,a0
            0x43FA,
            handler - 14, // lea handler(pc),a1
        ]
    }

    /// The RKRM's trap handler example ("Exec Tasks", Trap Handlers): a
    /// task's `tc_TrapCode` gets the exception with its number on top of
    /// the frame, and returns with `ADDQ.L #4,SP; RTE`. Here it keeps the
    /// number in D3 for the exit code. Every CPU, as the frame differs.
    #[test]
    fn a_tasks_trap_code_gets_the_exception_number_and_returns() {
        let mut words = set_trap_code(32).to_vec();
        words.extend_from_slice(&[
            0x2149, 0x0032, // move.l a1,50(a0)  tc_TrapCode
            0x7207, // moveq #7,d1
            0x7400, // moveq #0,d2
            0x82C2, // divu.w d2,d1
            0x2003, // move.l d3,d0
            0x4E75, // rts
            0x4E71, // nop
            0x2617, // handler: move.l (sp),d3
            0x588F, // addq.l #4,sp
            0x4E73, // rte
        ]);
        assert_eq!(words.len() * 2 - 6, 32);
        for cpu_type in [
            CpuType::M68000,
            CpuType::M68010,
            CpuType::M68020,
            CpuType::M68030,
            CpuType::M68040,
            CpuType::M68060,
        ] {
            let code = run_on(cpu_type, &words).unwrap_or_else(|e| panic!("{cpu_type:?}: {e:?}"));
            assert_eq!(code, 5, "{cpu_type:?}: the divide-by-zero vector");
        }
    }

    /// An exception in supervisor mode stops the run without calling
    /// `tc_TrapCode`; if the handler were called, the program would exit
    /// normally. The 68000 address error tests the group 0 frame, which
    /// has the SR at a different offset.
    #[test]
    fn an_exception_in_supervisor_mode_does_not_reach_the_tasks_trap_code() {
        let run_supervisor = |cpu_type, routine: &[u16]| {
            let mut words = set_trap_code(30).to_vec();
            words.extend_from_slice(&[
                0x2149, 0x0032, // move.l a1,50(a0)  tc_TrapCode
                0x4BFA, 0x000C, // lea routine(pc),a5
                0x4EAE, 0xFFE2, // jsr Supervisor(a6)
                0x4E75, // rts
                0x588F, // handler: addq.l #4,sp
                0x4E73, // rte
            ]);
            assert_eq!(words.len() * 2, 34);
            words.extend_from_slice(routine);
            words.push(0x4E73); // rte
            match run_on(cpu_type, &words) {
                Err(RuntimeError::UnexpectedStop { reason, pc }) => (reason, pc),
                other => panic!("{cpu_type:?}: {other:?}"),
            }
        };
        for cpu_type in [CpuType::M68000, CpuType::M68030, CpuType::M68060] {
            let (reason, pc) = run_supervisor(cpu_type, &[0x4E43]); // trap #3
            assert_eq!(pc, TRAP_TABLE_END + 34, "{cpu_type:?}: {reason}");
            assert!(
                reason.contains("TRAP #3") && reason.ends_with(", in supervisor mode"),
                "{cpu_type:?}: {reason}"
            );
        }
        // move.l $10001,d0
        let (reason, _) = run_supervisor(CpuType::M68000, &[0x2039, 0x0001, 0x0001]);
        assert!(
            reason.contains("address error") && reason.ends_with(", in supervisor mode"),
            "{reason}"
        );
    }

    /// The hint for an enabled FPU exception in supervisor mode must not
    /// point at a trap handler that need not exist: in supervisor mode the
    /// trap code is not called whether the program installed one or not,
    /// unlike the user-mode case, where reaching the default trap code
    /// does mean there was no handler (PR #710's review).
    #[test]
    fn the_supervisor_mode_fpu_hint_does_not_assert_a_trap_handler() {
        // No `tc_TrapCode` at all: movea.l 4.w,a6; lea routine(pc),a5;
        // jsr Supervisor(a6); rts.
        let mut words = vec![
            0x2C78, 0x0004, // movea.l 4.w,a6
            0x4BFA, 0x0008, // lea routine(pc),a5
            0x4EAE, 0xFFE2, // jsr Supervisor(a6)
            0x4E75, // rts
        ];
        assert_eq!(words.len() * 2, 14, "the lea displacement above");
        // routine: divide by zero with the exception enabled in the FPCR.
        words.extend_from_slice(&with_fpcr(
            0x0400,
            &[0x7001, 0xF200, 0x4000, 0xF23C, 0x4020, 0x0000, 0x0000],
        ));
        words.push(0x4E73); // rte
        let (reason, _) = fpu_stop(CpuType::M68030, true, &words);
        assert!(
            reason.contains("divide by zero") && reason.contains(", in supervisor mode"),
            "{reason}"
        );
        assert!(
            reason.contains("never reaches the trap code"),
            "the hint must say why no handler ran: {reason}"
        );
        assert!(
            !reason.contains("has no trap handler for it"),
            "the user-mode wording does not hold here: {reason}"
        );
    }

    /// A trap code that does not handle an exception passes it on to the
    /// one it replaced with the number still on the stack (the RKRM
    /// example's `notdiv0`), here `ExecBase.TaskTrapCode`, which stops the
    /// run at the `TRAP` itself: the frame has only the next instruction.
    #[test]
    fn a_trap_code_passing_an_exception_on_reaches_the_default() {
        let mut words = set_trap_code(24).to_vec();
        words.extend_from_slice(&[
            0x2149, 0x0032, // move.l a1,50(a0)  tc_TrapCode
            0x4E43, // trap #3, at +20
            0x4E75, // rts
            0x2078, 0x0004, // handler: movea.l 4.w,a0
            0x2F28, 0x0130, // move.l 304(a0),-(sp)  TaskTrapCode
            0x4E75, // rts
        ]);
        for cpu_type in [CpuType::M68000, CpuType::M68030] {
            match run_on(cpu_type, &words) {
                Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                    assert_eq!(pc, TRAP_TABLE_END + 20, "{cpu_type:?}");
                    assert!(
                        reason.starts_with("4e43 4e75: TRAP #3 on ")
                            && reason.contains("(exception vector 35)"),
                        "{cpu_type:?}: {reason}"
                    );
                }
                other => panic!("{cpu_type:?}: {other:?}"),
            }
        }
    }

    /// A program that sets its `tc_TrapCode` to NULL gets
    /// `ExecBase.TaskTrapCode`, as AROS's `M68KExceptionAction` falls
    /// back. Divide by zero on a 68000 stacks only the next instruction,
    /// which the report says; a 68020's format $2 frame has the DIVU.
    #[test]
    fn a_null_trap_code_falls_back_to_the_systems() {
        let words = [
            0x2C78, 0x0004, // movea.l 4.w,a6
            0x93C9, // suba.l a1,a1
            0x4EAE, 0xFEDA, // jsr FindTask(a6)
            0x2040, // movea.l d0,a0
            0x42A8, 0x0032, // clr.l 50(a0)  tc_TrapCode
            0x7207, // moveq #7,d1
            0x7400, // moveq #0,d2
            0x82C2, // divu.w d2,d1, at +20
            0x4E75, // rts
        ];
        let entry = TRAP_TABLE_END;
        let (reason, pc) = match run_on(CpuType::M68000, &words) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => (reason, pc),
            other => panic!("{other:?}"),
        };
        assert_eq!(pc, entry + 22);
        assert_eq!(
            reason,
            format!(
                "integer divide by zero on 68000 (exception vector 5), raised by the \
                 instruction before {:#010x}",
                entry + 22
            )
        );
        let (reason, pc) = match run_on(CpuType::M68020, &words) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => (reason, pc),
            other => panic!("{other:?}"),
        };
        assert_eq!(pc, entry + 20);
        assert_eq!(
            reason,
            "82c2 4e75: integer divide by zero on 68020 (exception vector 5)"
        );
    }

    /// The stop unwinds exec's frame and the exception number, so a
    /// debugger shown the failing instruction sees the stack pointer and
    /// SR it ran with.
    #[test]
    fn a_stop_at_the_default_trap_code_unwinds_the_exception_frame() {
        let words = [
            0x44FC, 0x0005, // move #5,ccr  (Z and C)
            0x4AFC, // illegal, at +4
        ];
        for cpu_type in [CpuType::M68000, CpuType::M68030, CpuType::M68060] {
            let mut mem = FlatMemory::new(0x2_0000);
            let entry = TRAP_TABLE_END;
            load_words(&mut mem, entry, &words);
            let mut rt = Runtime::new(
                M68kCpu::with_config(cpu_type, true),
                mem,
                StartConfig {
                    entry,
                    load_end: entry + 0x100,
                    ..StartConfig::default()
                },
            );
            let sp = rt.cpu.address_register(AddressRegister(7));
            let sr = rt.cpu.sr();
            match rt.run(&mut Vec::new(), None) {
                Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                    assert_eq!(pc, entry + 4, "{cpu_type:?}: {reason}");
                    assert!(
                        reason.contains("illegal instruction"),
                        "{cpu_type:?}: {reason}"
                    );
                }
                other => panic!("{cpu_type:?}: {other:?}"),
            }
            assert_eq!(
                rt.cpu.address_register(AddressRegister(7)),
                sp,
                "{cpu_type:?}"
            );
            assert_eq!(rt.cpu.sr(), (sr & !0x1F) | 0x05, "{cpu_type:?}");
        }
    }

    /// A small number on the stack is not an exception number unless the
    /// frame under it is of that vector (68010 on): a guest that pushes 5
    /// and jumps to `TaskTrapCode` gets the plain stop at the stub, not
    /// a divide-by-zero report built from unrelated stack words.
    #[test]
    fn a_jump_to_the_default_trap_code_with_a_number_pushed_is_not_a_report() {
        let stub = DEFAULT_TRAP_CODE_ADDR;
        let words = [
            0x4878,
            0x0005, // pea 5.w
            0x4EF9,
            (stub >> 16) as u16,
            stub as u16, // jmp stub
        ];
        match run_on(CpuType::M68030, &words) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                assert!(reason.starts_with("Illegal"), "{reason}");
                assert_eq!(pc, stub);
            }
            other => panic!("{other:?}"),
        }
    }

    /// With `tc_TrapCode` and `ExecBase.TaskTrapCode` both cleared, real
    /// exec would jump to address 0; here the default's report names the
    /// exception instead.
    #[test]
    fn cleared_trap_codes_still_name_the_exception() {
        let words = [
            0x2C78, 0x0004, // movea.l 4.w,a6
            0x42AE, 0x0130, // clr.l 304(a6)  TaskTrapCode
            0x93C9, // suba.l a1,a1
            0x4EAE, 0xFEDA, // jsr FindTask(a6)
            0x2040, // movea.l d0,a0
            0x42A8, 0x0032, // clr.l 50(a0)  tc_TrapCode
            0x4E43, // trap #3, at +20
            0x4E75, // rts
        ];
        match run_on(CpuType::M68020, &words) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                assert_eq!(pc, TRAP_TABLE_END + 20, "{reason}");
                assert!(reason.contains("TRAP #3"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// An odd longword read is an address error on a 68000; the report
    /// names the instruction and the address from the group 0 frame.
    #[test]
    fn a_68000_address_error_names_the_opcode_and_address() {
        let words = [
            0x2039, 0x0001, 0x0001, // move.l $10001,d0
            0x4E75, // rts
        ];
        match run_on(CpuType::M68000, &words) {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                let after = TRAP_TABLE_END + 6;
                assert_eq!(
                    reason,
                    format!(
                        "2039: address error on 68000 (exception vector 3), by the instruction \
                         2 to 10 bytes before {after:#010x}, accessing 0x00010001"
                    )
                );
                assert_eq!(pc, after);
            }
            other => panic!("{other:?}"),
        }
    }

    /// The 68000's group 0 frame keeps SR at offset 8: the unwind takes it
    /// from there and drops all 14 bytes.
    #[test]
    fn a_68000_address_error_unwinds_its_group_0_frame() {
        let words = [
            0x44FC, 0x0004, // move #4,ccr  (Z)
            0x2039, 0x0001, 0x0001, // move.l $10001,d0
            0x4E75, // rts
        ];
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::with_config(CpuType::M68000, false),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                ..StartConfig::default()
            },
        );
        let sp = rt.cpu.address_register(AddressRegister(7));
        let sr = rt.cpu.sr();
        assert!(matches!(
            rt.run(&mut Vec::new(), None),
            Err(RuntimeError::UnexpectedStop { .. })
        ));
        assert_eq!(rt.cpu.address_register(AddressRegister(7)), sp);
        assert_eq!(rt.cpu.sr(), (sr & !0x1F) | 0x04);
    }

    /// The stub's `ILLEGAL` is not the program's: a program with its own
    /// illegal-instruction handler (vector 4) and none for the FPU
    /// exception still stops with the FPU report. Here the vector 4
    /// handler would end the run with exit code 42.
    #[test]
    fn a_programs_illegal_instruction_handler_does_not_see_the_stub_560() {
        let entry = TRAP_TABLE_END;
        let handler = entry + 34;
        let mut words = vec![
            0x21FC, // move.l #handler,$10.w
            (handler >> 16) as u16,
            handler as u16,
            0x0010,
        ];
        // DZ enabled, then 1/0 (fdiv at +8 in the body, +26 overall)
        words.extend(with_fpcr(
            0x0400,
            &[0x7001, 0xF200, 0x4000, 0x7200, 0xF201, 0x4020],
        ));
        assert_eq!(entry + words.len() as u32 * 2, handler);
        words.extend_from_slice(&[
            0x7042, // moveq #42,d0
            0x2F7C, // move.l #EXIT_STUB_ADDR,2(sp)
            (EXIT_STUB_ADDR >> 16) as u16,
            EXIT_STUB_ADDR as u16,
            0x0002,
            0x4E73, // rte
        ]);
        for cpu_type in [CpuType::M68030, CpuType::M68060] {
            let (reason, pc) = fpu_stop(cpu_type, true, &words);
            assert!(
                reason.contains("floating-point divide by zero"),
                "{cpu_type:?}: {reason:?}"
            );
            assert_eq!(pc, entry + 26, "{cpu_type:?}");
        }
    }

    /// On a 68881/68882 an arithmetic exception never suggests `--fpsp`,
    /// which only does something on a 68040 or 68060: here the program
    /// enables DZ, divides by zero, then clears the FPCR (which does not
    /// take the held exception) before the FNOP takes it.
    #[test]
    fn a_6888x_exception_never_suggests_fpsp_560() {
        let mut words = vec![0x243C, 0, 0x0400, 0xF202, 0x9000];
        words.extend_from_slice(&[0x7001, 0xF200, 0x4000, 0x7200, 0xF201, 0x4020]);
        words.extend_from_slice(&[0x7400, 0xF202, 0x9000]); // moveq #0,d2; fmove.l d2,fpcr
        words.extend_from_slice(&[0xF280, 0x0000]);
        for cpu_type in [CpuType::M68020, CpuType::M68030] {
            for fpsp in [false, true] {
                let (reason, _) = fpu_stop(cpu_type, fpsp, &words);
                assert!(
                    reason.contains("floating-point divide by zero") && !reason.contains("hint"),
                    "{cpu_type:?}: {reason:?}"
                );
            }
        }
    }

    /// An overflow or underflow the program enabled is its own, with or
    /// without `--fpsp`, and on a 68881/68882 too: no `--fpsp` hint.
    #[test]
    fn an_enabled_overflow_or_underflow_is_the_programs_560() {
        for cpu_type in [
            CpuType::M68020,
            CpuType::M68030,
            CpuType::M68040,
            CpuType::M68060,
        ] {
            let cpu = format!("{cpu_type:?}")[1..].to_string();
            for (exponent, enable, what, vec_num) in [
                (0x7FF0, 0x1000, "overflow", 53),
                (0x000F, 0x0800, "underflow", 51),
            ] {
                // lea x(pc),a0; fmove.x (a0),fp0; fmul.x fp0,fp0 (body+8);
                // bra.w past x; x
                let body = [
                    0x41FA, 0x000E, 0xF210, 0x4800, 0xF200, 0x0023, 0x6000, 0x000E, exponent,
                    0x0000, 0x8000, 0x0000, 0x0000, 0x0000,
                ];
                for fpsp in [false, true] {
                    let (reason, pc) = fpu_stop(cpu_type, fpsp, &with_fpcr(enable, &body));
                    assert!(
                        reason.starts_with(&format!(
                            "f200 0023: floating-point {what} on {cpu} (exception vector {vec_num})"
                        )) && !reason.contains("--fpsp"),
                        "{cpu_type:?} fpsp={fpsp}: got {reason:?}"
                    );
                    assert_eq!(pc, TRAP_TABLE_END + 18, "{cpu_type:?} {what}");
                }
            }
        }
    }

    #[test]
    fn m68040_packed_store_is_reported_at_its_own_address() {
        // MOVEA.L #$10000,A0, then FMOVE.P FP0,(A0){#0} at +6, then NOP:
        // vector 55 in a format $3 frame whose PC is the next instruction
        let (reason, pc) = unhandled_fpu_trap_reason(
            CpuType::M68040,
            &[0x207C, 0x0001, 0x0000, 0xF210, 0x6C00, 0x4E71],
        );
        assert!(
            reason.starts_with(
                "f210 6c00: unimplemented FPU operand data type on 68040 (exception vector 55)"
            ),
            "got {reason:?}"
        );
        assert_eq!(pc, TRAP_TABLE_END + 6);
    }

    #[test]
    fn m68060_64_bit_mulu_is_reported_at_its_own_address() {
        // MULU.L D2,D3:D2, then NOP: vector 61, a format $0 frame
        let (reason, pc) = unhandled_fpu_trap_reason(CpuType::M68060, &[0x4C02, 0x3402, 0x4E71]);
        assert!(
            reason.starts_with(
                "4c02 3402: unimplemented integer instruction on 68060 (exception vector 61)"
            ),
            "got {reason:?}"
        );
        assert_eq!(pc, TRAP_TABLE_END);
    }

    /// A handler installed in a vector table `VBR` points at, rather than
    /// the one at address 0, is the one an exception runs (what the real
    /// `68040.library` does to catch the illegal `MOVEC` of its CPU probe).
    #[test]
    fn an_exception_handler_is_looked_up_through_vbr() {
        let entry = TRAP_TABLE_END;
        let table = entry + 0x200; // inside the program image, clear of the heap
        let handler_addr = entry + 0x40;
        let words = [
            0x207C, // movea.l #table,a0
            (table >> 16) as u16,
            table as u16,
            0x4E7B, // movec a0,vbr
            0x8801,
            0x4AFC, // ILLEGAL: vector 4, at table + 0x10
        ];
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        // moveq #0x42,d0; suba.l a0,a0; movec a0,vbr (back to the table at 0, whose
        // vector 4 is empty); ILLEGAL -- which now stops the run.
        load_words(
            &mut mem,
            handler_addr,
            &[0x7042, 0x91C8, 0x4E7B, 0x8801, 0x4AFC],
        );
        mem.write_u32(table + 0x10, handler_addr);
        let mut rt = Runtime::new(
            M68kCpu::with_config(CpuType::M68020, false),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                ..StartConfig::default()
            },
        );
        rt.start_in_supervisor_mode(); // for the MOVEC
        let mut out = Vec::new();
        match rt.run(&mut out, None) {
            Err(RuntimeError::UnexpectedStop { pc, .. }) => assert_eq!(
                pc,
                handler_addr + 8,
                "the stop should come from the handler VBR names"
            ),
            other => panic!("expected the VBR handler's own Illegal trap, got {other:?}"),
        }
        assert_eq!(rt.cpu.data_register(DataRegister(0)), 0x42);
    }

    /// With `VBR` pointing at a table whose F-line vector is empty, an
    /// F-line opcode on a 68020 with no FPU is declined like any other
    /// unhandled trap: a clean unexpected stop at that instruction, not a
    /// jump to address 0 (as when the handler was looked up at the absolute
    /// vector but taken through `VBR`). (The 68060's own unimplemented-FPU
    /// exception is delivered inside the CPU core and does not come through
    /// here, so it is outside what this covers.)
    #[test]
    fn an_empty_f_line_vector_under_a_moved_vbr_is_declined_cleanly() {
        let entry = TRAP_TABLE_END;
        let table = entry + 0x200;
        let words = [
            0x207C, // movea.l #table,a0
            (table >> 16) as u16,
            table as u16,
            0x4E7B, // movec a0,vbr
            0x8801,
            0xF200, // an F-line opcode: no FPU here
            0x000A,
        ];
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::with_config(CpuType::M68020, false),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                ..StartConfig::default()
            },
        );
        rt.start_in_supervisor_mode(); // for the MOVEC
        let mut out = Vec::new();
        match rt.run(&mut out, None) {
            Err(RuntimeError::UnexpectedStop { pc, reason }) => {
                assert_eq!(pc, entry + 10, "stopped at the F-line opcode: {reason}")
            }
            other => panic!("expected a clean unexpected stop, got {other:?}"),
        }
    }

    #[test]
    fn guest_installed_fpu_handler_runs_instead_of_the_trap_entry_stub() {
        // issue #167 (second half): a guest program that installs its
        // own real handler at vector 11's slot *before* triggering the
        // 68060 FPU-disabled exception (the real "probe for an FPU"
        // idiom) must have that handler run, not this runtime's own
        // pre-seeded trap entry stub -- the pre-seed happens once at setup
        // time, strictly before the guest's own code runs, so an
        // ordinary later guest write simply overwrites it like any
        // other guest memory write.
        let entry = TRAP_TABLE_END;
        // Entry: a single real F-line FPU opcode (the same encoding used
        // throughout this module's and crate::backend's FPU-trap tests).
        let words = [0xF200, 0x0000];
        // A tiny "handler", placed well clear of the entry program: a
        // distinctive moveq #0x42,d0 then an ILLEGAL opcode of its own
        // (at an address distinct from DEFAULT_TRAP_CODE_ADDR),
        // so a successful run is observable both by D0's value and by
        // the trap's own pc differing from the default trap code's address.
        let handler_addr = entry + 0x20;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        load_words(&mut mem, handler_addr, &[0x7042, 0x4AFC]);
        let load_end = entry + 0x100;
        let cpu = M68kCpu::with_config(CpuType::M68060, false);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end,
                ..StartConfig::default()
            },
        );
        // First, the pre-seed this issue's fix installs (what every real
        // Runtime construction site does)...
        // ...then the guest's own real handler overwrites it, exactly as
        // an ordinary guest write would during startup/FPU-probing.
        rt.mem.write_u32(vector_11_slot_addr(), handler_addr);

        let mut out = Vec::new();
        let result = rt.run(&mut out, None);

        match result {
            Err(RuntimeError::UnexpectedStop { reason, pc }) => {
                assert_eq!(
                    pc,
                    handler_addr + 2,
                    "expected the trap to come from the guest's own handler, not the default trap code"
                );
                assert_ne!(pc, DEFAULT_TRAP_CODE_ADDR);
                assert!(
                    reason.contains("illegal instruction"),
                    "expected an illegal-instruction trap, got {reason:?}"
                );
            }
            other => panic!("expected the guest handler's own Illegal trap, got {other:?}"),
        }
        assert_eq!(
            rt.cpu.data_register(DataRegister(0)),
            0x42,
            "the guest's own handler should have run (and set D0) before trapping"
        );
    }

    #[test]
    fn putstr_writes_string_and_exits_zero() {
        // Program: D1 = pointer to "hi\0" (stored right after the code),
        // jsr -948(a6), moveq #0,d0, rts.
        let entry = TRAP_TABLE_END;
        // 7 code words (14 bytes) precede the string: move.l #imm,d1 (3
        // words), jsr <disp16>(a6) (2 words), moveq (1 word), rts (1 word).
        let str_addr = entry + 14;

        let mut words = vec![
            0x223C, // move.l #imm,d1 (imm follows as 2 words)
        ];
        words.push((str_addr >> 16) as u16);
        words.push(str_addr as u16);
        words.push(0x4EAE); // jsr <disp16>(a6)
        words.push(0xFC4C); // -948
        words.push(0x7000); // moveq #0,d0
        words.push(0x4E75); // rts

        let mut rt = runtime_with_program(&words);
        // Write "hi\0" at str_addr (as raw bytes into the memory before running).
        {
            let mem = &mut rt.mem;
            mem.write_u8(str_addr, b'h');
            mem.write_u8(str_addr + 1, b'i');
            mem.write_u8(str_addr + 2, 0);
        }

        let mut out = Vec::new();
        let mut events = Vec::new();
        let code = rt
            .run(
                &mut out,
                Some(&mut |ev: &TraceEvent| events.push(ev.clone())),
            )
            .expect("run should succeed");

        assert_eq!(code, 0);
        assert_eq!(out, b"hi");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].library, "dos.library");
        assert_eq!(events[0].lvo, LVO_PUTSTR);
        assert_eq!(events[0].handler_name, "PutStr");
    }

    #[test]
    fn nonzero_exit_code_is_propagated() {
        // moveq #42,d0 ; rts
        let words = [0x702A, 0x4E75];
        let mut rt = runtime_with_program(&words);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 42);
        assert!(out.is_empty());
    }

    #[test]
    fn unregistered_lvo_reports_unknown_call_error() {
        // jsr -100(a6) where a6 = DOS_LIBRARY_BASE but nothing is
        // registered at that offset; moveq/rts never reached.
        let words = [0x4EAE, (-100i16) as u16];
        let mut rt = runtime_with_program(&words);

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(DispatchError::UnknownCall { pc, .. }) => {
                assert_eq!(pc, DOS_LIBRARY_BASE.wrapping_sub(100));
            }
            other => panic!("expected UnknownCall, got {other:?}"),
        }
    }

    #[test]
    fn library_table_register_writes_aline_opcode() {
        let mut mem = FlatMemory::new(0x2000);
        let mut table: LibraryTable<M68kCpu> = LibraryTable::new();
        let slot = table.register(
            &mut mem,
            DOS_LIBRARY_BASE,
            LVO_PUTSTR,
            "dos.library",
            "PutStr",
            putstr_handler::<M68kCpu>,
        );
        let addr = DOS_LIBRARY_BASE.wrapping_add(LVO_PUTSTR as u32);
        assert_eq!(mem.read_u16(addr), 0xA000 | slot);
    }

    #[test]
    fn exit_stub_address_is_inside_reserved_region_and_traps() {
        // After Runtime::new, the exit sentinel word is a real A-line
        // opcode (not zeroed/garbage), so landing on it always traps.
        let rt = runtime_with_program(&[0x4E75]); // rts
        assert_eq!(rt.mem.read_u16(EXIT_STUB_ADDR) & 0xF000, 0xA000);
    }

    // --- stack-size handling / stack-overflow detection (Phase 3 stage 6) ---

    #[test]
    fn start_config_default_stack_size_is_used_when_unspecified() {
        // `..StartConfig::default()` (as every other test call site in
        // this crate uses) picks up DEFAULT_STACK_SIZE.
        let rt = runtime_with_program(&[0x4E75]); // rts
        let task = rt.current_task();
        let lower = rt.mem.read_u32(task + crate::exectask::TC_SPLOWER);
        let upper = rt.mem.read_u32(task + crate::exectask::TC_SPUPPER);
        assert_eq!(upper - lower, DEFAULT_STACK_SIZE);
    }

    #[test]
    fn stack_size_below_minimum_is_clamped_not_rejected() {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[0x4E75]); // rts
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                args: Vec::new(),
                stack_size: 1, // far below MIN_STACK_SIZE
                attn_flags: 0,
                ..StartConfig::default()
            },
        );
        let task = rt.current_task();
        let lower = rt.mem.read_u32(task + crate::exectask::TC_SPLOWER);
        let upper = rt.mem.read_u32(task + crate::exectask::TC_SPUPPER);
        assert_eq!(
            upper - lower,
            MIN_STACK_SIZE,
            "a too-small stack_size should be clamped up to MIN_STACK_SIZE, not honored as-is"
        );
    }

    #[test]
    fn stack_overflow_a7_out_of_bounds_is_detected_before_dispatch() {
        // movea.l #0,a7 (clearly outside any plausible stack region),
        // then a library call (PutStr; a6 is still DOS_LIBRARY_BASE per
        // Runtime::new's default seed) to reach the next trap-dispatch
        // boundary, where Runtime::run checks A7 against the current
        // task's tc_SPLower/tc_SPUpper before ever invoking the handler.
        // The jsr itself pushes a return address first (predecrementing
        // A7 by 4, wrapping from 0 to 0xFFFFFFFC), so that's the A7
        // value the check actually observes.
        let words = [
            0x2E7C, 0x0000, 0x0000, // movea.l #0,a7
            0x4EAE, 0xFC4C, // jsr -948(a6)  (PutStr)
            0x4E75, // rts (never reached)
        ];
        let mut rt = runtime_with_program(&words);

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(DispatchError::StackOverflow {
                a7, lower, upper, ..
            }) => {
                assert_eq!(a7, 0u32.wrapping_sub(4));
                assert!(lower > 0 && upper > lower);
            }
            other => panic!("expected StackOverflow, got {other:?}"),
        }
        let msg = err.to_string();
        assert!(msg.contains("stack overflow"), "unexpected message: {msg}");
        assert!(
            msg.contains("--stack"),
            "diagnostic should suggest --stack: {msg}"
        );
    }

    // --- a stack of the program's own (issue #592) ---

    /// A runtime whose program saves `A7`, moves it to each of `a7s` in turn
    /// calling `PutStr` (so the dispatch loop checks it) after each, then puts
    /// `A7` back, calls once more and returns. The code is written over the default program's.
    fn runtime_that_moves_a7_through(a7s: &[u32]) -> Runtime<M68kCpu> {
        let mut rt = runtime_with_program(&[0x4E75]);
        let entry = TRAP_TABLE_END;
        let string = entry + 0x80; // an empty string, in zeroed memory
        let mut words = vec![
            0x2A4F, // movea.l a7,a5
            0x223C,
            (string >> 16) as u16,
            string as u16, // move.l #string,d1
        ];
        for &a7 in a7s {
            words.extend_from_slice(&[0x2E7C, (a7 >> 16) as u16, a7 as u16]); // movea.l #a7,a7
            words.extend_from_slice(&[0x4EAE, 0xFC4C]); // jsr -948(a6)  (PutStr)
        }
        // movea.l a5,a7 ; jsr PutStr (back on the task's stack) ; rts
        words.extend_from_slice(&[0x2E4D, 0x4EAE, 0xFC4C, 0x4E75]);
        load_words(&mut rt.mem, entry, &words);
        rt
    }

    fn overflow_of(err: RuntimeError) -> (u32, u32, u32, bool) {
        match err {
            RuntimeError::Dispatch(DispatchError::StackOverflow {
                a7,
                lower,
                upper,
                private,
            }) => (a7, lower, upper, private),
            other => panic!("expected StackOverflow, got {other:?}"),
        }
    }

    #[test]
    fn a_program_on_a_stack_of_its_own_is_not_a_stack_overflow() {
        // `exg d0,sp` after an AllocMem, as Dreamsweeper does: Kickstart 3.1
        // and 3.2 object to nothing of it (a call, a Forbid() and a Delay()
        // that switches the task out, all on such a stack, in Copperline).
        let mut rt = runtime_that_moves_a7_through(&[]);
        let block = rt.heap.alloc(&mut rt.mem, 4096).expect("a block");
        let top = block + 4096;
        let mut rt2 = runtime_that_moves_a7_through(&[top - 16, top - 64]);
        let block2 = rt2.heap.alloc(&mut rt2.mem, 4096).expect("a block");
        assert_eq!(block2, block, "the same heap, the same first block");
        let mut out = Vec::new();
        rt2.run(&mut out, None)
            .expect("a stack of its own is no overflow");
        assert!(
            rt2.private_stacks.is_empty(),
            "back on the task's own stack at the end"
        );
    }

    #[test]
    fn running_off_the_end_of_a_stack_of_its_own_is_a_stack_overflow() {
        let probe = runtime_that_moves_a7_through(&[]);
        let mut heap = probe.heap;
        let mut mem = probe.mem;
        let block = heap.alloc(&mut mem, 4096).expect("a block");
        let off_the_end = block + 4096 + 0x2000;
        assert!(
            heap.live_alloc_containing(off_the_end).is_none(),
            "nothing live there"
        );
        let mut rt = runtime_that_moves_a7_through(&[block + 4000, off_the_end]);
        assert_eq!(rt.heap.alloc(&mut rt.mem, 4096).expect("a block"), block);
        let mut out = Vec::new();
        let (a7, lower, upper, private) =
            overflow_of(rt.run(&mut out, None).expect_err("past the block"));
        assert_eq!((lower, upper, private), (block, block + 4096, true));
        assert!(a7 > upper);
        let message = DispatchError::StackOverflow {
            a7,
            lower,
            upper,
            private,
        }
        .to_string();
        assert!(message.contains("switched to"), "{message}");
        assert!(!message.contains("try running"), "{message}");
    }

    #[test]
    fn stack_report_follows_the_stack_the_program_is_on() {
        let probe = runtime_that_moves_a7_through(&[]);
        let (mut heap, mut mem) = (probe.heap, probe.mem);
        let block = heap.alloc(&mut mem, 4096).expect("a block");
        let mut rt = runtime_that_moves_a7_through(&[block + 4000]);
        assert_eq!(rt.heap.alloc(&mut rt.mem, 4096).expect("a block"), block);
        rt.enable_stack_report();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run");
        let report = rt.stack_usage_report().expect("enabled");
        let private = report
            .iter()
            .find(|e| e.sp_lower == block)
            .expect("an entry for the block the program switched to");
        assert_eq!(private.sp_upper, block + 4096);
        assert!(
            private.min_a7_seen < block + 4000 && private.min_a7_seen >= block,
            "the deepest A7 seen in the block, {:#x}",
            private.min_a7_seen
        );
        assert!(report.len() >= 2, "and the task's own stack's");
    }

    #[test]
    fn a_stack_in_a_block_that_has_been_freed_is_an_overflow() {
        // On a stack of its own, the program frees the block (FreeMem, exec
        // -210 with A1 = block, D0 = size) and carries on in it.
        let probe = runtime_that_moves_a7_through(&[]);
        let (mut heap, mut mem) = (probe.heap, probe.mem);
        let block = heap.alloc(&mut mem, 4096).expect("a block");
        let mut rt = runtime_that_moves_a7_through(&[block + 4000]);
        assert_eq!(rt.heap.alloc(&mut rt.mem, 4096).expect("a block"), block);
        rt.heap
            .free(block)
            .expect("free it behind the program's back");
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).expect_err("not a live block");
        let (_, _, _, private) = overflow_of(err);
        assert!(!private);
    }

    #[test]
    fn a_small_allocation_is_not_taken_for_a_stack() {
        let probe = runtime_that_moves_a7_through(&[]);
        let (mut heap, mut mem) = (probe.heap, probe.mem);
        let small = heap.alloc(&mut mem, 64).expect("a block");
        let mut rt = runtime_that_moves_a7_through(&[small + 32]);
        assert_eq!(rt.heap.alloc(&mut rt.mem, 64).expect("a block"), small);
        let mut out = Vec::new();
        let (_, _, _, private) = overflow_of(rt.run(&mut out, None).expect_err("too small"));
        assert!(!private);
    }

    #[test]
    fn the_block_below_the_stack_just_left_is_an_overflow_not_a_switch() {
        // A descent off the bottom of the task's stack reaches the block
        // right below it first: that one is never taken for a stack of the
        // program's own.
        let mut rt = runtime_that_moves_a7_through(&[]);
        let task = rt.current_task();
        let lower = rt.mem.read_u32(task + crate::exectask::TC_SPLOWER);
        let below = lower - 0x1000;
        if rt
            .heap
            .alloc_abs(&mut rt.mem, below, 0x1000, 0x1000)
            .is_none()
        {
            // The heap does not cover that address in this layout: the
            // neighbour question does not arise.
            return;
        }
        let mut rt2 = runtime_that_moves_a7_through(&[below + 0x800]);
        rt2.heap
            .alloc_abs(&mut rt2.mem, below, 0x1000, 0x1000)
            .expect("the same block");
        let mut out = Vec::new();
        let (_, _, _, private) = overflow_of(rt2.run(&mut out, None).expect_err("the neighbour"));
        assert!(!private);
    }

    #[test]
    fn stack_overflow_with_inverted_bounds_reports_task_corruption_not_stack_size() {
        // A guest that overflows and keeps running without any library
        // call (seen in the wild: a panic handler that re-panicked
        // forever while formatting its own message) pushes A7 down
        // through the guest heap and overwrites the task struct itself
        // before the next trap lets check_stack fire. The bounds
        // it then reads are stack debris, recognizable when inverted
        // (lower > upper -- a state no runtime code path ever writes).
        // Suggesting --stack for that case is actively misleading (the
        // reported numbers don't even change with --stack), so the
        // Display must name the task-struct corruption instead.
        let err = DispatchError::StackOverflow {
            a7: 0x0001_6D20,
            lower: 0x2190_0001,
            upper: 0x2190_0000,
            private: false,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("inverted"),
            "inverted bounds should be called out: {msg}"
        );
        assert!(
            msg.contains("will not help"),
            "should warn that --stack can't fix this: {msg}"
        );
        assert!(
            !msg.contains("try running"),
            "must not suggest a larger --stack for corrupted bounds: {msg}"
        );
    }

    #[test]
    fn fline_trap_routes_through_a_guest_installed_exception_handler() {
        // Real hardware feature-detection idiom (e.g. probing for an
        // FPU): execute a real F-line opcode with a handler installed
        // at vector 11 (address 0x2C = 11*4). The handler sets D0=42
        // and RTEs back; execution should then resume with the
        // following RTS reporting that value as the exit code, proving
        // both the trap->handler jump and the RTE-back round trip work.
        let entry = TRAP_TABLE_END;
        let handler_addr = entry + 0x40;
        let words = [0xF200u16, 0x4E75]; // dc.w $F200 (F-line) ; rts
        // A real F-line handler is responsible for advancing the
        // stacked return PC past the trapping instruction itself before
        // RTE (real hardware always stacks the *trapping* instruction's
        // own address for this exception class, per Cpu::
        // take_hardware_exception's doc comment -- unlike TRAP #n, it's
        // not "resume after me" by default). `$F200` is one word, so
        // +2. addq.l #2,(2,a7) ; moveq #42,d0 ; rte
        let handler_words = [0x54AFu16, 0x0002, 0x702A, 0x4E73];

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        load_words(&mut mem, handler_addr, &handler_words);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: handler_addr + 0x10,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        // vector 11 = LINE_1111 (F-line), over exec's entry stub, as a
        // guest's own write at startup would be
        rt.mem.write_u32(11 * 4, handler_addr);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 42,
            "guest's own F-line handler should have run and RTE'd back"
        );
    }

    #[test]
    fn fline_trap_with_no_handler_installed_reports_unexpected_stop() {
        // Same F-line opcode, but no handler of the guest's own at vector
        // 11: exec's default trap code stops the run, naming it.
        let words = [0xF200u16, 0x4E75];
        let mut rt = runtime_with_program(&words);

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::UnexpectedStop { reason, .. } => {
                assert_eq!(
                    reason,
                    "f200 4e75: FPU instruction on 68000 with no FPU (exception vector 11)"
                );
            }
            other => panic!("expected UnexpectedStop, got {other:?}"),
        }
    }

    #[test]
    fn small_stack_overflow_from_deep_pushes_is_detected() {
        // A deliberately tiny stack (the clamped minimum) and 2000
        // unconditional pushes -- standing in for the "recurses/pushes
        // deeply" bug class vamos is known to hit -- followed by a
        // library call to reach the next trap-dispatch boundary where
        // the overflow is actually detected.
        let entry = TRAP_TABLE_END;
        let push_d0 = 0x2F00u16; // move.l d0,-(a7)
        let mut words: Vec<u16> = (0..2000).map(|_| push_d0).collect();
        words.push(0x4EAE); // jsr <disp16>(a6)
        words.push(0xFC4C); // -948 (PutStr)
        words.push(0x4E75); // rts (never reached)

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let load_end = entry + (words.len() as u32) * 2 + 16;
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                stack_size: MIN_STACK_SIZE,
                attn_flags: 0,
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(DispatchError::StackOverflow { .. }) => {}
            other => panic!("expected StackOverflow from deep pushes, got {other:?}"),
        }
        assert!(err.to_string().contains("stack overflow"));
    }

    #[test]
    fn additional_handler_can_be_registered_before_run() {
        // Registers a second fake library call (an arbitrary made-up LVO
        // on the same fake dos base) and checks it gets dispatched and
        // its result (D0 = 7) survives to become the process exit code.
        let entry = TRAP_TABLE_END;
        let words = [0x4EAE, (-200i16) as u16, 0x4E75]; // jsr -200(a6) ; rts
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        // Disjoint private-field access (same module tree) lets us borrow
        // `table` and `mem` independently, which `library_table_mut()`
        // alone can't do since it needs `mem` too.
        rt.table.register(
            &mut rt.mem,
            DOS_LIBRARY_BASE,
            -200,
            "dos.library",
            "Fake",
            |ctx: &mut HandlerContext<'_, M68kCpu>| {
                ctx.cpu.set_data_register(DataRegister(0), 7);
                Ok(())
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 7);
    }

    #[test]
    fn register_by_name_looks_up_lvo_and_writes_opcode() {
        use crate::lvos::dos::DOS_LVOS;

        let mut mem = FlatMemory::new(0x2000);
        let mut table: LibraryTable<M68kCpu> = LibraryTable::new();
        let slot = table
            .register_by_name(
                &mut mem,
                DOS_LIBRARY_BASE,
                DOS_LVOS,
                "dos.library",
                "PutStr",
                putstr_handler::<M68kCpu>,
            )
            .expect("PutStr is in DOS_LVOS");

        // PutStr's real LVO is -948; register_by_name should have looked
        // that up and written the trapping opcode at base - 948.
        let addr = DOS_LIBRARY_BASE.wrapping_sub(948);
        assert_eq!(mem.read_u16(addr), 0xA000 | slot);
    }

    #[test]
    fn register_by_name_unknown_function_is_an_error_not_a_panic() {
        use crate::lvos::dos::DOS_LVOS;

        let mut mem = FlatMemory::new(0x2000);
        let mut table: LibraryTable<M68kCpu> = LibraryTable::new();
        let err = table
            .register_by_name(
                &mut mem,
                DOS_LIBRARY_BASE,
                DOS_LVOS,
                "dos.library",
                "TotallyNotARealFunction",
                putstr_handler::<M68kCpu>,
            )
            .unwrap_err();
        assert_eq!(
            err,
            DispatchError::UnknownLibraryFunction {
                library: "dos.library".to_string(),
                name: "TotallyNotARealFunction".to_string(),
            }
        );
    }

    #[test]
    fn unknown_call_diagnostic_names_the_function_when_table_is_known() {
        use crate::lvos::dos::DOS_LVOS;

        // Register PutStr by name (populates the base -> table map), then
        // jsr an unrelated, unregistered LVO on the same base: -978 is the
        // private DosGetString's offset, and no handler is registered for it.
        let entry = TRAP_TABLE_END;
        let words = [0x4EAE, (-978i16) as u16, 0x4E75]; // jsr -978(a6) ; rts
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.table
            .register_by_name(
                &mut rt.mem,
                DOS_LIBRARY_BASE,
                DOS_LVOS,
                "dos.library",
                "PutStr",
                putstr_handler::<M68kCpu>,
            )
            .expect("PutStr is in DOS_LVOS");

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(call) => {
                let DispatchError::UnknownCall { candidates, .. } = &call else {
                    panic!("expected UnknownCall, got {call:?}");
                };
                // The same pc is a plausible small offset from every other
                // base; only the one whose table names it is listed (#538).
                assert_eq!(
                    candidates,
                    &[("dos.library/DosGetString".to_string(), -978)],
                    "expected only the dos.library/DosGetString (-978) candidate"
                );
                let message = call.to_string();
                assert!(
                    message.starts_with(
                        "unhandled library call: dos.library/DosGetString (-978) is not implemented"
                    ),
                    "got {message}"
                );
            }
            other => panic!("expected UnknownCall, got {other:?}"),
        }
    }

    #[test]
    fn unknown_call_diagnostic_falls_back_to_raw_offset_without_a_table() {
        // Same shape as the PutStr-only default registration in
        // Runtime::new (bare `register`, no table recorded): an unknown
        // LVO on that base should still report the library name with a
        // plain numeric offset, not panic or silently omit the candidate.
        let words = [0x4EAE, (-100i16) as u16]; // jsr -100(a6)
        let mut rt = runtime_with_program(&words);

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(DispatchError::UnknownCall { candidates, .. }) => {
                assert!(
                    candidates
                        .iter()
                        .any(|(lib, offset)| lib == "dos.library" && *offset == -100),
                    "expected a dos.library (-100) candidate, got {candidates:?}"
                );
            }
            other => panic!("expected UnknownCall, got {other:?}"),
        }
    }

    // --- T12: exec.library OpenLibrary/OldOpenLibrary/CloseLibrary,
    // process startup (A0/D0 args, heap placement, AbsExecBase) ---

    /// `movea.l #imm32,An` opcode (source: immediate long, destination:
    /// address register direct). The immediate follows as two words.
    fn movea_imm(n: u16) -> u16 {
        0x207C | (n << 9)
    }

    /// `movea.l Dx,An` opcode (source: data register direct,
    /// destination: address register direct).
    fn movea_dn(an: u16, dn: u16) -> u16 {
        0x2040 | (an << 9) | dn
    }

    /// `jsr <disp16>(An)` opcode. The 16-bit displacement follows as one
    /// word.
    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }

    const MOVEQ_D0_0: u16 = 0x7000; // moveq #0,d0
    const RTS: u16 = 0x4E75;

    /// Appends a `movea.l #imm32,An` (3 words: opcode + hi + lo) to
    /// `words`.
    fn push_movea_imm(words: &mut Vec<u16>, an: u16, imm: u32) {
        words.push(movea_imm(an));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }

    /// `move.l #imm32,Dn` opcode (source: immediate long, destination:
    /// data register direct). The immediate follows as two words.
    fn move_imm_dn(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    /// Appends a `move.l #imm32,Dn` (3 words: opcode + hi + lo) to
    /// `words`.
    fn push_move_imm_dn(words: &mut Vec<u16>, dn: u16, imm: u32) {
        words.push(move_imm_dn(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }

    /// Appends a `jsr <disp16>(An)` (2 words) to `words`.
    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }

    /// `TaggedOpenLibrary(tag)` (LVO -810) as a guest calls it: exit code =
    /// the library base it returns.
    fn run_tagged_open_library(tag: u32) -> u32 {
        let entry = TRAP_TABLE_END;
        let mut words = Vec::new();
        words.push(0x203C); // move.l #tag,d0
        words.push((tag >> 16) as u16);
        words.push(tag as u16);
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -810);
        words.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed") as u32
    }

    #[test]
    fn tagged_open_library_opens_the_libraries_the_tags_name_20() {
        // The 3.1 Shell's first call: TaggedOpenLibrary(4) is dos.library.
        assert_eq!(run_tagged_open_library(4), DOS_LIBRARY_BASE);
        // utility.library is tag 7, and is the same base OpenLibrary gives.
        assert_eq!(run_tagged_open_library(7), UTILITY_LIBRARY_BASE);
    }

    #[test]
    fn tagged_open_library_of_a_tag_it_does_not_know_is_null_20() {
        assert_eq!(run_tagged_open_library(0), 0);
        assert_eq!(run_tagged_open_library(11), 0);
    }

    #[test]
    fn open_library_of_dos_returns_dos_base() {
        // A1 = "dos.library"\0, A6 = EXEC_LIBRARY_BASE, jsr OpenLibrary
        // (-552(a6)), rts -- D0 (and hence the exit code) is whatever
        // OpenLibrary put there.
        let entry = TRAP_TABLE_END;
        let name = b"dos.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder, patched below
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        // Patch A1's immediate (the two words right after the movea
        // opcode at index 0) now that str_addr is known.
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, DOS_LIBRARY_BASE,
            "OpenLibrary(\"dos.library\") should return DOS_LIBRARY_BASE in D0"
        );
    }

    #[test]
    fn open_library_of_unknown_name_found_on_disk_auto_creates_fake_and_succeeds() {
        // OpenLibrary("xyz.library") succeeds (never fails at
        // OpenLibrary time for a library actually present on the
        // configured Vfs's LIBS: -- see open_library_common's doc
        // comment), returning some fake base in D0; only calling a
        // vector on that base fails.
        let tmp = TempDir::new("open-library-found");
        fs::create_dir(tmp.path().join("libs")).unwrap();
        fs::write(tmp.path().join("libs").join("xyz.library"), b"").unwrap();

        let entry = TRAP_TABLE_END;
        let name = b"xyz.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("xyz.library") -> D0
        words.push(movea_dn(6, 0)); // A6 = D0 (the fake base)
        push_jsr(&mut words, 6, -6); // call an arbitrary vector on it
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(DispatchError::HandlerFailed { library, lvo, .. }) => {
                assert_eq!(library, "xyz.library");
                assert_eq!(lvo, -6);
            }
            other => panic!("expected a HandlerFailed naming xyz.library, got {other:?}"),
        }
    }

    #[test]
    fn open_library_with_a_full_path_name_resolves_that_path_directly() {
        // Per the NDK autodoc's own OpenLibrary FUNCTION text: "A full
        // path name for the library name is legitimate. For example
        // 'wp:libs/wp.library'." -- issue #15, found running the real
        // SAS/C compiler driver (`sc`), which explicitly opens
        // "sc:libs/sc1.library". A name containing ':' must be resolved
        // as-is, not prefixed with LIBS: (which would look for
        // "LIBS:sc:libs/sc1.library", never found).
        let tmp = TempDir::new("open-library-full-path");
        fs::create_dir(tmp.path().join("custom")).unwrap();
        fs::write(tmp.path().join("custom").join("xyz.library"), b"").unwrap();

        let entry = TRAP_TABLE_END;
        let name = b"sys:custom/xyz.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("sys:custom/xyz.library") -> D0
        words.push(movea_dn(6, 0)); // A6 = D0 (the fake base)
        push_jsr(&mut words, 6, -6); // call an arbitrary vector on it
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        match err {
            RuntimeError::Dispatch(DispatchError::HandlerFailed { library, lvo, .. }) => {
                assert_eq!(library, "sys:custom/xyz.library");
                assert_eq!(lvo, -6);
            }
            other => panic!("expected a HandlerFailed naming the full path, got {other:?}"),
        }
    }

    #[test]
    fn open_library_of_unknown_name_not_found_on_disk_returns_null() {
        // No xyz.library file anywhere on the configured Vfs's LIBS: --
        // real OpenLibrary would fail for a genuinely-missing
        // disk-based library, so this must return NULL in D0 rather
        // than auto-creating a fake.
        let tmp = TempDir::new("open-library-missing");
        fs::create_dir(tmp.path().join("libs")).unwrap();

        let entry = TRAP_TABLE_END;
        let name = b"xyz.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("xyz.library") -> D0
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "OpenLibrary of a missing disk library should return NULL"
        );
    }

    #[test]
    fn open_library_of_unknown_name_with_no_vfs_returns_null() {
        // No Vfs configured at all: same "no disk to search" reasoning
        // as every other path-based dos.library call's established
        // convention -- can't confirm the library exists, so this must
        // not optimistically fake success either.
        let entry = TRAP_TABLE_END;
        let name = b"xyz.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("xyz.library") -> D0
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "OpenLibrary with no Vfs at all should return NULL");
    }

    #[test]
    fn open_library_of_standard_workbench_math_library_succeeds_with_real_header() {
        // mathtrans.library (and friends) ship as a standard, mandatory
        // part of every real Workbench 3.1 install -- unlike an
        // arbitrary optional disk library, real OpenLibrary for one of
        // these essentially never fails, so this runtime treats them
        // like the ROM-resident set (see STANDARD_WORKBENCH_LIBRARIES):
        // always succeeds, even with no Vfs configured at all. The fake
        // base it gets must also carry a real-looking struct Library
        // header (lib_Node.ln_Type/lib_Version/lib_Revision) at positive
        // offsets, not just the negative-offset jump table -- found
        // while running the real PhxAss assembler, which reads a field
        // there before deciding how to use the library.
        let entry = TRAP_TABLE_END;
        let name = b"mathtrans.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("mathtrans.library") -> D0
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let base = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(base, 0, "mathtrans.library should always open");

        assert_eq!(
            rt.mem.read_u8(base.wrapping_add(LIB_NODE_TYPE_OFFSET)),
            NT_LIBRARY
        );
        assert_eq!(
            rt.mem.read_u16(base.wrapping_add(LIB_VERSION_OFFSET)),
            LIBRARY_VERSION
        );
        assert_eq!(
            rt.mem.read_u16(base.wrapping_add(LIB_REVISION_OFFSET)),
            LIBRARY_REVISION
        );
    }

    #[test]
    fn lib_negsize_reaches_the_deepest_handler() {
        let mut rt = runtime_with_program(&[RTS]);
        rt.enable_bsdsocket(crate::bsdsocket::NetAccess::Host);
        let negsize = |rt: &Runtime<M68kCpu>, base: u32| {
            rt.mem.read_u16(base.wrapping_add(LIB_NEGSIZE_OFFSET))
        };
        assert!(negsize(&rt, DOS_LIBRARY_BASE) >= LVO_PUTSTR.unsigned_abs() as u16);
        assert!(
            negsize(&rt, EXEC_LIBRARY_BASE) >= 552,
            "OpenLibrary is -552"
        );
        let deepest = crate::lvos::bsdsocket::BSDSOCKET_LVOS
            .iter()
            .map(|entry| entry.lvo.unsigned_abs() as u16)
            .max();
        assert_eq!(Some(negsize(&rt, BSDSOCKET_LIBRARY_BASE)), deepest);
    }

    #[test]
    fn vectors_stay_clear_of_each_other_and_of_library_headers() {
        // The built-in libraries' jump tables interleave, so each vector
        // must have a word of its own, and none may sit in a struct
        // Library, as graphics.library's once did in bsdsocket.library's.
        let mut rt = runtime_with_program(&[RTS]);
        rt.enable_bsdsocket(crate::bsdsocket::NetAccess::Host);
        let table = &rt.table;
        let mut vectors: HashMap<u32, String> = HashMap::new();
        for slot in table.slots.values().filter(|slot| slot.lvo != 0) {
            let base = table.bases[&slot.library];
            let addr = base.wrapping_add(slot.lvo as u32);
            let name = format!("{} {}", slot.library, slot.handler_name);
            if let Some(previous) = vectors.insert(addr, name.clone()) {
                panic!("{name} and {previous} share the vector at {addr:#06x}");
            }
        }
        for (&addr, name) in &vectors {
            for (library, &base) in &table.bases {
                assert!(
                    !(base..base + LIB_STRUCT_SIZE).contains(&addr),
                    "{name}'s vector at {addr:#06x} is inside {library}'s header"
                );
            }
        }
    }

    #[test]
    fn open_library_of_real_builtin_library_fails_when_requested_version_too_high() {
        // Issue #218: OpenLibrary("intuition.library", 99) returned a
        // valid base (lib_Version 40) instead of NULL. The registry-hit
        // branch for a `Real`/`Faked` library (unlike the `Loaded` --
        // genuine disk-loaded -- branch, already checked since issue
        // #92) never compared `lib_Version` against the requested
        // version at all. D0 = 99 is the requested version; real
        // Kickstart's check is a `CMP.W`, so only the low word matters.
        let entry = TRAP_TABLE_END;
        let name = b"intuition.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_move_imm_dn(&mut words, 0, 99); // D0 = requested version
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("intuition.library", 99) -> D0
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "OpenLibrary(\"intuition.library\", 99) should return NULL: \
             lib_Version 40 < requested 99"
        );
    }

    #[test]
    fn open_library_of_real_builtin_library_succeeds_when_requested_version_satisfied() {
        // The other half of issue #218's fix: a requested version at or
        // below the real lib_Version (40) must still succeed exactly as
        // before.
        let entry = TRAP_TABLE_END;
        let name = b"intuition.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder
        push_move_imm_dn(&mut words, 0, 36); // D0 = requested version
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary("intuition.library", 36) -> D0
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(
            code as u32, 0,
            "OpenLibrary(\"intuition.library\", 36) should succeed: 36 <= lib_Version 40"
        );
    }

    #[test]
    fn close_library_is_a_no_op() {
        // A1 = DOS_LIBRARY_BASE, A6 = EXEC_LIBRARY_BASE, jsr
        // CloseLibrary (-414(a6)); then explicitly zero D0 and exit, so
        // a clean 0 exit code proves CloseLibrary didn't error or crash
        // (it isn't expected to touch D0 itself).
        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, DOS_LIBRARY_BASE);
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -414); // CloseLibrary
        words.push(MOVEQ_D0_0);
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("CloseLibrary should be a no-op, not error");
        assert_eq!(code, 0);
    }

    /// L4: `CloseLibrary(NULL)` must stay a safe no-op -- real
    /// `CloseLibrary` tolerates a `NULL` base (see
    /// `close_library_handler`'s doc), and [`LibraryRegistry::
    /// loaded_library_by_base`] would never find a `Loaded` library at
    /// address 0 anyway, but this asserts the explicit early-return, not
    /// just the registry miss.
    #[test]
    fn close_library_of_null_is_a_no_op() {
        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 = NULL
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -414); // CloseLibrary(NULL)
        words.push(MOVEQ_D0_0);
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("CloseLibrary(NULL) should be a no-op, not error");
        assert_eq!(code, 0);
    }

    /// L4: `CloseLibrary` of a [`LibraryKind::Faked`] base (an
    /// auto-created vamos-style stub) must also stay a no-op --
    /// [`LibraryRegistry::loaded_library_by_base`] only ever matches a
    /// genuinely [`LibraryKind::Loaded`] base, so a faked one falls
    /// through to the same early return as `Real`. The name must be one
    /// that *actually* produces a fake base with no `Vfs` configured:
    /// only [`STANDARD_WORKBENCH_LIBRARIES`] names fake-succeed then (an
    /// arbitrary unknown name would just return `NULL`, silently turning
    /// this into a second copy of the `NULL` test above), and
    /// `layers.library` is on that list without being backed by a
    /// `Real` registered base (unlike `mathieeesingbas.library`, which
    /// this test used before it got a real implementation).
    #[test]
    fn close_library_of_a_faked_base_is_a_no_op() {
        let entry = TRAP_TABLE_END;
        let name = b"layers.library\0";

        let mut words = Vec::new();
        push_movea_imm(&mut words, 1, 0); // A1 placeholder, patched below
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -552); // OpenLibrary -> D0 = fake base
        words.push(movea_dn(1, 0)); // A1 = D0 (the fake base -- CloseLibrary's argument)
        words.push(0x2400); // move.l d0,d2 -- keep the base for the exit code
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE);
        push_jsr(&mut words, 6, -414); // CloseLibrary(fake base)
        words.push(0x2002); // move.l d2,d0 -- exit code = the base
        words.push(RTS);
        let str_addr = entry + (words.len() as u32) * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, str_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: str_addr + name.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("CloseLibrary of a faked base should be a no-op, not error");
        // The exit code is the fake base itself: non-zero proves the open
        // really did fake-succeed (the guard this test's doc comment
        // explains -- an unknown name with no Vfs would return NULL and
        // quietly test nothing new).
        assert_ne!(code, 0, "the open should have produced a fake base");
    }

    #[test]
    fn location_4_holds_exec_library_base() {
        let rt = runtime_with_program(&[RTS]);
        assert_eq!(
            rt.mem.read_u32(ABS_EXEC_BASE_ADDR),
            EXEC_LIBRARY_BASE,
            "guest address 4 (AbsExecBase) should hold EXEC_LIBRARY_BASE"
        );
    }

    #[test]
    fn a0_d0_hold_the_joined_newline_terminated_command_line() {
        let rt = runtime_with_program_and_args(&[RTS], vec!["foo".to_string(), "bar".to_string()]);
        let a0 = rt.cpu.address_register(AddressRegister(0));
        let d0 = rt.cpu.data_register(DataRegister(0));
        assert_eq!(
            d0, 9,
            "\"foo bar \\n\" is 9 bytes (issue #63: trailing space before '\\n')"
        );
        let bytes: Vec<u8> = (0..d0).map(|i| rt.mem.read_u8(a0 + i)).collect();
        assert_eq!(bytes, b"foo bar \n");
        // A defensive NUL immediately follows, not counted in D0.
        assert_eq!(rt.mem.read_u8(a0 + d0), 0);
    }

    #[test]
    fn command_line_quotes_and_frames_byte_arguments() {
        assert_eq!(command_line::<&[u8]>(&[]), b"\n");
        // A Latin-1 argument stays one byte per character.
        assert_eq!(
            command_line(&[&b"caf\xe9"[..], b"two words", b""]),
            b"caf\xe9 \"two words\" \"\" \n"
        );
        assert_eq!(command_line(&["a*b"]), b"\"a**b\" \n");
    }

    /// [`quote_arg_bytes`] on a string, for these tests.
    fn quote_arg_if_needed(arg: &str) -> String {
        let mut out = Vec::new();
        quote_arg_bytes(arg.as_bytes(), &mut out);
        String::from_utf8(out).expect("quoting only adds ASCII")
    }

    #[test]
    fn quote_arg_if_needed_leaves_plain_words_untouched() {
        assert_eq!(quote_arg_if_needed("WORK:hello.txt"), "WORK:hello.txt");
        assert_eq!(quote_arg_if_needed("COMMENT"), "COMMENT");
    }

    #[test]
    fn quote_arg_if_needed_quotes_a_multi_word_argument() {
        assert_eq!(
            quote_arg_if_needed("test comment from Filenote"),
            "\"test comment from Filenote\""
        );
    }

    #[test]
    fn quote_arg_if_needed_escapes_embedded_quotes_and_asterisks() {
        assert_eq!(quote_arg_if_needed(r#"say "hi""#), r#""say *"hi*"""#);
        assert_eq!(quote_arg_if_needed("a*b c"), "\"a**b c\"");
    }

    #[test]
    fn quote_arg_if_needed_leaves_key_equals_value_for_readargs() {
        // Quoted, ITER=0 would never match the ITER keyword.
        assert_eq!(quote_arg_if_needed("ITER=0"), "ITER=0");
        assert_eq!(quote_arg_if_needed("TO=a b"), "\"TO=a b\"");
    }

    #[test]
    fn quote_arg_if_needed_quotes_an_empty_argument() {
        assert_eq!(quote_arg_if_needed(""), "\"\"");
    }

    #[test]
    fn a0_d0_command_line_re_quotes_a_multi_word_argument_so_readargs_sees_one_token() {
        // Found via the real Workbench 3.1.4 Filenote binary: without
        // re-quoting, a multi-word host argv element (e.g. a comment
        // string) silently became several separate ReadArgs tokens.
        let rt = runtime_with_program_and_args(
            &[RTS],
            vec!["COMMENT".to_string(), "a whole sentence".to_string()],
        );
        let a0 = rt.cpu.address_register(AddressRegister(0));
        let d0 = rt.cpu.data_register(DataRegister(0));
        let bytes: Vec<u8> = (0..d0).map(|i| rt.mem.read_u8(a0 + i)).collect();
        assert_eq!(bytes, b"COMMENT \"a whole sentence\" \n");
    }

    #[test]
    fn pr_arguments_points_at_the_same_command_line_buffer_as_a0() {
        // Found running the real `sidick/micropython` Amiga port:
        // its own startup reads argv from `pr_Arguments` (the
        // `struct Process` field), not from A0/D0 -- left at NULL, it
        // always decided "no arguments" and fell back to its REPL
        // even with a real script path passed on the command line.
        // See `exectask::PR_ARGUMENTS_OFFSET`'s doc.
        let rt = runtime_with_program_and_args(&[RTS], vec!["script.py".to_string()]);
        let a0 = rt.cpu.address_register(AddressRegister(0));
        let pr_arguments = rt
            .mem
            .read_u32(rt.task + crate::exectask::PR_ARGUMENTS_OFFSET);
        assert_eq!(
            pr_arguments, a0,
            "pr_Arguments should point at the same buffer A0 does"
        );
        assert_eq!(
            crate::guestmem::read_c_string(&rt.mem, pr_arguments),
            b"script.py \n"
        );
    }

    #[test]
    fn the_command_line_is_also_in_the_input_buffer_for_readargs() {
        // vbcc's startup code writes a NUL over the command line's '\n'
        // as it splits the A0 buffer into argv; ReadArgs, reading the A0
        // buffer, then saw "LIST\0" where the user typed LIST. It reads
        // the Input() buffer now, as on AmigaOS.
        let mut rt = runtime_with_program_and_args(&[RTS], vec!["LIST".to_string()]);
        let a0 = rt.cpu.address_register(AddressRegister(0));
        let d0 = rt.cpu.data_register(DataRegister(0));
        rt.mem.write_u8(a0 + d0 - 1, 0);
        assert_eq!(rt.dos.input_buf, b"LIST \n");
    }

    #[test]
    fn empty_args_still_produce_a_bare_newline_command_line() {
        let rt = runtime_with_program_and_args(&[RTS], Vec::new());
        let a0 = rt.cpu.address_register(AddressRegister(0));
        let d0 = rt.cpu.data_register(DataRegister(0));
        assert_eq!(d0, 1);
        assert_eq!(rt.mem.read_u8(a0), b'\n');
    }

    #[test]
    fn raw_command_line_bypasses_args_joining_and_newline_appending() {
        // RunCommand's real, documented semantics (see StartConfig::
        // raw_command_line's doc): argptr/argsize passed through
        // verbatim, unlike ordinary args -- no space-joining, no
        // trailing '\n'.
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[RTS]);
        let load_end = entry + 0x100;
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: vec!["ignored".to_string()],
                raw_command_line: Some(b"run cmd".to_vec()),
                ..StartConfig::default()
            },
        );
        let a0 = rt.cpu.address_register(AddressRegister(0));
        let d0 = rt.cpu.data_register(DataRegister(0));
        assert_eq!(
            d0, 7,
            "D0 should be the raw buffer's own length, not args-derived"
        );
        let bytes: Vec<u8> = (0..d0).map(|i| rt.mem.read_u8(a0 + i)).collect();
        assert_eq!(bytes, b"run cmd");
        // The usual defensive NUL still follows, same as the args-based path.
        assert_eq!(rt.mem.read_u8(a0 + d0), 0);
    }

    /// The CPU library's own code ranges are its loaded segments, found
    /// through the name it was opened by -- nothing before it is opened, and
    /// no other library's.
    #[test]
    fn the_cpu_librarys_code_ranges_are_its_loaded_segments() {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[RTS]);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        assert!(
            rt.cpu_library_code_ranges().is_empty(),
            "no CPU library asked for"
        );
        rt.prepare_cpu_library("CPULIB:68040.library").unwrap();
        assert!(rt.cpu_library_code_ranges().is_empty(), "not opened yet");

        // Pretend the library's two segments were loaded, and another
        // library's one.
        let (seg_a, seg_b, other) = (
            rt.heap.alloc(&mut rt.mem, 0x100).unwrap(),
            rt.heap.alloc(&mut rt.mem, 0x200).unwrap(),
            rt.heap.alloc(&mut rt.mem, 0x40).unwrap(),
        );
        rt.registry
            .register_loaded("CPULIB:68040.library", 0x9000, 0x1111, None);
        rt.registry
            .register_loaded("mmu.library", 0x9100, 0x2222, None);
        rt.dos.seglists.insert(0x1111, vec![seg_a, seg_b]);
        rt.dos.seglists.insert(0x2222, vec![other]);
        let mut ranges = rt.cpu_library_code_ranges();
        ranges.sort_unstable();
        assert_eq!(ranges, vec![(seg_a, seg_a + 0x100), (seg_b, seg_b + 0x200)]);
    }

    /// `prepare_cpu_library` puts an `input.device` node on the device list
    /// (the real CPU libraries look for it) and starts the program at its
    /// own prologue; the open has not failed until the prologue says so.
    #[test]
    fn prepare_cpu_library_adds_input_device_and_redirects_the_start() {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[RTS]);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let device_list = EXEC_LIBRARY_BASE + EXEC_BASE_DEVICELIST_OFFSET;
        assert_eq!(
            crate::execlist::find_name_impl(&rt.mem, device_list, b"input.device"),
            0,
            "no input.device unless asked for"
        );
        assert!(
            !rt.cpu_library_open_failed(),
            "nothing asked for, nothing failed"
        );
        rt.prepare_cpu_library("CPULIB:68060.library").unwrap();
        assert_ne!(
            crate::execlist::find_name_impl(&rt.mem, device_list, b"input.device"),
            0
        );
        // The ROM modules `mmu.library` looks for: expansion.library found,
        // with the next module 64 bytes on (a 32-byte "ROM" window).
        let array = rt
            .mem
            .read_u32(EXEC_LIBRARY_BASE + EXEC_BASE_RESMODULES_OFFSET);
        let (first, second) = (rt.mem.read_u32(array), rt.mem.read_u32(array + 4));
        assert_eq!(rt.mem.read_u32(array + 8), 0, "the array ends");
        let name_of =
            |resident: u32| crate::guestmem::read_c_string(&rt.mem, rt.mem.read_u32(resident + 14));
        assert_eq!(name_of(first), b"expansion.library");
        assert_eq!(name_of(second), b"exec.library");
        assert_eq!(second - first, 0x40);
        assert_eq!(rt.mem.read_u16(first), 0x4AFC);
        assert_eq!(
            rt.mem.read_u32(first + 2),
            first,
            "rt_MatchTag points at itself"
        );
        // `FindResident("expansion.library")` finds it, `exec.library`
        // too, and nothing else (run the program directly, skipping the
        // prologue, which would try to open a library).
        let prologue = rt.cpu.pc();
        let names_at = entry + 0x300;
        let results_at = entry + 0x340;
        let wanted: [(&[u8], u32); 3] = [
            (b"expansion.library", first),
            (b"exec.library", second),
            (b"graphics.library", 0),
        ];
        let mut words = vec![
            0x2C7C, // movea.l #EXEC_LIBRARY_BASE,a6
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
        ];
        for (i, (name, _)) in wanted.iter().enumerate() {
            let name_at = names_at + i as u32 * 0x20;
            let result_at = results_at + i as u32 * 4;
            crate::guestmem::write_c_string(&mut rt.mem, name_at, name);
            words.extend_from_slice(&[
                0x227C, // movea.l #name,a1
                (name_at >> 16) as u16,
                name_at as u16,
                0x4EAE, // jsr FindResident(a6)
                (-96i16) as u16,
                0x23C0, // move.l d0,result.l
                (result_at >> 16) as u16,
                result_at as u16,
            ]);
        }
        words.push(RTS);
        load_words(&mut rt.mem, entry, &words);
        rt.cpu.set_pc(entry);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        for (i, (name, expect)) in wanted.iter().enumerate() {
            assert_eq!(
                rt.mem.read_u32(results_at + i as u32 * 4),
                *expect,
                "FindResident({:?})",
                String::from_utf8_lossy(name)
            );
        }
        rt.cpu.set_pc(prologue);
        assert_ne!(rt.cpu.pc(), entry, "starts at the prologue");
        assert!(
            !rt.cpu_library_open_failed(),
            "not failed before it has run"
        );
        // The prologue ends by jumping to the program's real start.
        let prologue = rt.cpu.pc();
        assert!(
            rt.prepare_cpu_library("CPULIB:68060.library").is_err(),
            "a second CPU library for the same run is refused"
        );
        assert_eq!(rt.mem.read_u16(prologue + 42), 0x4EF9);
        assert_eq!(rt.mem.read_u32(prologue + 44), entry);
    }

    /// MMULib's libraries `SetFunction` the `BeginIO` of `input.device`. The
    /// stand-in was a bare node, so the `JMP` was written over the memory
    /// below it, the end of the program's BSS (issue #705).
    #[test]
    fn patching_the_stand_in_input_devices_begin_io_stays_in_its_own_jump_table_705() {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        let load_end = entry + 0x400;
        load_words(&mut mem, entry, &[RTS]);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.prepare_cpu_library("CPULIB:68040.library").unwrap();
        let device_list = EXEC_LIBRARY_BASE + EXEC_BASE_DEVICELIST_OFFSET;
        let node = crate::execlist::find_name_impl(&rt.mem, device_list, b"input.device");
        // Seven vectors, rounded up to a longword as `MakeLibrary` does.
        assert_eq!(rt.mem.read_u16(node + LIB_NEGSIZE_OFFSET), 44);
        assert!(
            rt.heap.size_of_live_alloc(node - 44).is_some(),
            "the vectors are part of the node's own block"
        );
        let routine = rt.mem.read_u32(node - 30 + 2);
        assert_eq!(rt.mem.read_u32(routine), 0x7000_4E75, "moveq #0,d0; rts");

        let new_begin_io = entry + 0x200;
        load_words(
            &mut rt.mem,
            entry,
            &[
                0x2C7C, // movea.l #EXEC_LIBRARY_BASE,a6
                (EXEC_LIBRARY_BASE >> 16) as u16,
                EXEC_LIBRARY_BASE as u16,
                0x227C, // movea.l #node,a1
                (node >> 16) as u16,
                node as u16,
                0x307C, // movea.w #-30,a0
                (-30i16) as u16,
                0x203C, // move.l #new_begin_io,d0
                (new_begin_io >> 16) as u16,
                new_begin_io as u16,
                0x4EAE, // jsr SetFunction(a6)
                (-420i16) as u16,
                0x23C0, // move.l d0,(load_end - 4).l
                ((load_end - 4) >> 16) as u16,
                (load_end - 4) as u16,
                RTS,
            ],
        );
        let snapshot = |rt: &Runtime<M68kCpu>| -> Vec<u8> {
            (node - 108..node - 44).map(|a| rt.mem.read_u8(a)).collect()
        };
        let below = snapshot(&rt);
        rt.cpu.set_pc(entry);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.mem.read_u32(load_end - 4), routine, "the old function");
        assert_eq!(rt.mem.read_u16(node - 30), 0x4EF9);
        assert_eq!(rt.mem.read_u32(node - 30 + 2), new_begin_io);
        for lvo in [6, 12, 18, 24, 36, 42] {
            assert_eq!(rt.mem.read_u32(node - lvo + 2), routine, "-{lvo}");
        }
        assert!(snapshot(&rt) == below, "nothing below the table changed");
    }

    /// The Shell's reply is recognised by its startup packet's message
    /// becoming a reply message, not by `dp_Port` naming this task's own
    /// port -- so a reply sent by any process counts.
    #[test]
    fn shell_return_code_follows_the_packets_message_not_the_replying_task() {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[RTS]);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        assert_eq!(rt.shell_return_code(), None, "no Shell started");

        const PACKET: u32 = 0x1_0000;
        const MSG: u32 = 0x1_0100;
        rt.shell_packet = PACKET;
        rt.mem.write_u32(PACKET, MSG); // dp_Link
        rt.mem.write_u32(PACKET + 4, 0x1_0200); // dp_Port: some other task's port
        rt.mem.write_u32(PACKET + 12, 7); // dp_Res1
        rt.mem
            .write_u8(MSG + crate::execlist::LN_TYPE, crate::execlist::NT_MESSAGE);
        assert_eq!(rt.shell_return_code(), None, "not replied yet");

        rt.mem
            .write_u8(MSG + crate::execlist::LN_TYPE, crate::execlist::NT_REPLYMSG);
        assert_eq!(rt.shell_return_code(), Some(7));
    }

    /// A guest (or a CPU library) owns all 256 exception vectors, 48-55
    /// included: filling them must not touch what the runtime keeps from
    /// `0x400` up. `CacheControl` reads its cache bits back from guest
    /// memory and the continuation stub's opcode must still be in place.
    #[test]
    fn filling_every_exception_vector_leaves_the_runtime_cells_intact() {
        let mut words = vec![
            0x2C7C, // movea.l #EXEC_LIBRARY_BASE,a6
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
        ];
        for vector in 2..256u32 {
            // move.l #0x0BAD0BAD,<vector*4>.l
            words.extend_from_slice(&[0x23FC, 0x0BAD, 0x0BAD, 0, (vector * 4) as u16]);
        }
        words.extend_from_slice(&[
            0x7000, // moveq #0,d0   (newBits)
            0x7200, // moveq #0,d1   (mask: change nothing)
            0x4EAE, // jsr CacheControl(a6)
            (-648i16) as u16,
            RTS,
        ]);
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                // 254 stores of 10 bytes each, plus the rest.
                load_end: entry + 0x1000,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        // Before the guest writes anything, vectors 2-63 but the
        // interrupts hold exec's trap entry stubs, and the rest are
        // genuinely zero (not the "unknown call" sentinel), up to the
        // address the runtime's own cells start at.
        for vector in 2..256u32 {
            let expected = if vector < 64 && !(24..=31).contains(&vector) {
                TRAP_ENTRY_STUBS_ADDR + 2 * vector
            } else {
                0
            };
            assert_eq!(
                rt.memory().read_u32(vector * 4),
                expected,
                "vector {vector}"
            );
        }
        assert_eq!(TRAP_TABLE_BASE, 256 * 4);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, CACHE_BITS_DEFAULT);
        let mem = rt.memory();
        assert_eq!(
            mem.read_u16(CONTINUATION_STUB_ADDR),
            0xA000 | CONTINUATION_SLOT
        );
        assert_eq!(mem.read_u16(TASK_EXIT_STUB_ADDR), 0xA000 | TASK_EXIT_SLOT);
        assert_eq!(mem.read_u32(0xDC), 0x0BAD_0BAD, "vector 55 is the guest's");
        assert_eq!(
            mem.read_u32(0x3FC),
            0x0BAD_0BAD,
            "vector 255 is the guest's"
        );
    }

    #[test]
    fn heap_starts_at_load_end() {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &[RTS]);
        let load_end = entry + 0x40; // already 4-byte aligned
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        // Since Phase 3 stage 5, the fake current task struct (see
        // crate::exectask) and its process-name string are allocated
        // from the heap *before* the command-line buffer, so A0 (the
        // command-line buffer's address) no longer equals load_end
        // directly. And since the cli_StandardInput fix (issue #13),
        // the eagerly-allocated Input() file handle is the first heap
        // use -- which itself first lazily creates the console
        // handler MsgPort its fh_Type points at (issue #24) -- so the
        // task struct sits after both of those rather than at load_end
        // itself. The Output() handle follows, allocated just as eagerly so
        // the task's pr_COS can point at it.
        // 36 = execlist::MSGPORT_SIZE (34) rounded to the heap's 4-byte
        // granularity; 56 = dosfile::FILE_HANDLE_BLOCK_SIZE (the 52 bytes
        // DOS gives a FileHandle and the size before them), once per handle.
        assert_eq!(rt.task, load_end + 36 + 56 + 56);
        let a0 = rt.cpu.address_register(AddressRegister(0));
        assert!(
            a0 > load_end,
            "A0 (command-line buffer) should sit after the task struct + name string"
        );
    }

    // --- ContinuationStack / trampoline primitive (L2) ---
    //
    // These tests build small hand-assembled "guest subroutines" and
    // exercise ContinuationStack::trampoline directly from custom
    // LibraryHandlers, the same way a future L3 OpenLibrary state
    // machine will. The headline case (test 1) is exactly what
    // execfmt.rs's RawDoFmt PutChProc/Supervisor stepping loops cannot
    // do: a trampolined guest subroutine that itself makes an ordinary
    // library call mid-flight.
    mod trampoline {
        use super::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        /// A fresh library base for these tests, far from every real/
        /// fake base this runtime otherwise registers, so hand-picked
        /// LVOs here can never collide with a real dos/exec/utility.
        /// library registration.
        const TEST_LIB_BASE: u32 = 0x1_8000;
        const LVO_OUTER: i32 = -4;
        const LVO_INNER: i32 = -8;

        fn moveq_d0(imm: u8) -> u16 {
            MOVEQ_D0_0 | u16::from(imm)
        }

        /// `movea.l #TEST_LIB_BASE,a6` -- same encoding `execfmt.rs`'s
        /// tests use for `#EXEC_LIBRARY_BASE`.
        fn movea_test_lib_to_a6() -> [u16; 3] {
            [
                0x207C | (6 << 9),
                (TEST_LIB_BASE >> 16) as u16,
                TEST_LIB_BASE as u16,
            ]
        }

        fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
            [0x4EAE, disp as u16]
        }

        /// Builds a runtime whose program is `main_words`, followed
        /// immediately (word-aligned) by `sub_words` -- returning the
        /// runtime plus the guest address `sub_words` was loaded at, so
        /// callers can hand that address to `ContinuationStack::
        /// trampoline` as `subroutine_entry`.
        fn runtime_with_main_and_subroutine(
            main_words: &[u16],
            sub_words: &[u16],
        ) -> (Runtime<M68kCpu>, u32) {
            let entry = TRAP_TABLE_END;
            let sub_addr = entry + (main_words.len() as u32) * 2;
            let mut all = main_words.to_vec();
            all.extend_from_slice(sub_words);
            let mut mem = FlatMemory::new(0x2_0000);
            load_words(&mut mem, entry, &all);
            let load_end = sub_addr + (sub_words.len() as u32) * 2 + 64;
            let rt = Runtime::new(
                M68kCpu::new(),
                mem,
                StartConfig {
                    entry,
                    load_end,
                    args: Vec::new(),
                    ..StartConfig::default()
                },
            );
            (rt, sub_addr)
        }

        #[test]
        fn trampolined_subroutine_can_itself_make_a_library_call() {
            // main:      movea.l #TEST_LIB_BASE,a6 ; jsr LVO_OUTER(a6) ; rts
            // subroutine: jsr LVO_INNER(a6) ; moveq #0x7E,d0 ; rts
            //
            // TestOuter's handler trampolines into `subroutine` instead
            // of doing any work itself; `subroutine` calls TestInner (an
            // ordinary registered library handler -- dispatched by the
            // *same* main loop, zero new machinery) before overwriting
            // D0 with a value only reachable if it ran to completion.
            // The continuation reads that value, records it, and writes
            // the run's actual exit code -- proving control flow really
            // went main -> OUTER (host) -> subroutine (guest) -> INNER
            // (host) -> back into subroutine (guest) -> continuation
            // (host) -> back to main's own `rts`.
            let mut main_words = movea_test_lib_to_a6().to_vec();
            main_words.extend_from_slice(&jsr_disp16_a6(LVO_OUTER));
            main_words.push(RTS);

            let mut sub_words = jsr_disp16_a6(LVO_INNER).to_vec();
            sub_words.push(moveq_d0(0x7E));
            sub_words.push(RTS);

            let (mut rt, sub_addr) = runtime_with_main_and_subroutine(&main_words, &sub_words);

            let inner_called = Rc::new(Cell::new(false));
            let continuation_saw_d0 = Rc::new(Cell::new(None::<u32>));

            {
                let inner_called = inner_called.clone();
                rt.table.register(
                    &mut rt.mem,
                    TEST_LIB_BASE,
                    LVO_INNER,
                    "testlib",
                    "TestInner",
                    move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                        inner_called.set(true);
                        ctx.cpu.set_data_register(DataRegister(0), 0x55);
                        Ok(())
                    },
                );
            }
            {
                let continuation_saw_d0 = continuation_saw_d0.clone();
                rt.table.register(
                    &mut rt.mem,
                    TEST_LIB_BASE,
                    LVO_OUTER,
                    "testlib",
                    "TestOuter",
                    move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                        let continuation_saw_d0 = continuation_saw_d0.clone();
                        ctx.continuations.trampoline(
                            ctx.cpu,
                            ctx.mem,
                            sub_addr,
                            move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                                let d0 = ctx.cpu.data_register(DataRegister(0));
                                continuation_saw_d0.set(Some(d0));
                                ctx.cpu.set_data_register(DataRegister(0), 0xAB);
                                Ok(())
                            },
                        );
                        Ok(())
                    },
                );
            }

            let mut out = Vec::new();
            let code = rt.run(&mut out, None).expect("run should succeed");

            assert!(inner_called.get(), "TestInner should have been dispatched");
            assert_eq!(
                continuation_saw_d0.get(),
                Some(0x7E),
                "continuation should observe the subroutine's own D0, set after \
                 its library call returned"
            );
            assert_eq!(
                code, 0xAB,
                "the run's final exit code should be the continuation's value, \
                 reached via main's own untouched rts"
            );
        }

        #[test]
        fn chained_phases_run_in_order_and_return_to_original_caller() {
            // A continuation that itself trampolines into a second guest
            // subroutine with a second continuation. Both must run, in
            // order, before control returns to main's own `rts`.
            let mut main_words = movea_test_lib_to_a6().to_vec();
            main_words.extend_from_slice(&jsr_disp16_a6(LVO_OUTER));
            main_words.push(RTS);

            // subroutine1: moveq #0x11,d0 ; rts
            let sub1_words = vec![moveq_d0(0x11), RTS];
            // subroutine2: moveq #0x22,d0 ; rts
            let sub2_words = vec![moveq_d0(0x22), RTS];

            let entry = TRAP_TABLE_END;
            let sub1_addr = entry + (main_words.len() as u32) * 2;
            let sub2_addr = sub1_addr + (sub1_words.len() as u32) * 2;
            let mut all = main_words.clone();
            all.extend_from_slice(&sub1_words);
            all.extend_from_slice(&sub2_words);
            let mut mem = FlatMemory::new(0x2_0000);
            load_words(&mut mem, entry, &all);
            let mut rt = Runtime::new(
                M68kCpu::new(),
                mem,
                StartConfig {
                    entry,
                    load_end: sub2_addr + (sub2_words.len() as u32) * 2 + 64,
                    args: Vec::new(),
                    ..StartConfig::default()
                },
            );

            let order = Rc::new(RefCell::new(Vec::<&'static str>::new()));

            {
                let order = order.clone();
                rt.table.register(
                    &mut rt.mem,
                    TEST_LIB_BASE,
                    LVO_OUTER,
                    "testlib",
                    "TestOuter",
                    move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                        let order = order.clone();
                        ctx.continuations.trampoline(
                            ctx.cpu,
                            ctx.mem,
                            sub1_addr,
                            move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                                assert_eq!(ctx.cpu.data_register(DataRegister(0)), 0x11);
                                order.borrow_mut().push("phase1");
                                let order = order.clone();
                                ctx.continuations.trampoline(
                                    ctx.cpu,
                                    ctx.mem,
                                    sub2_addr,
                                    move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                                        assert_eq!(ctx.cpu.data_register(DataRegister(0)), 0x22);
                                        order.borrow_mut().push("phase2");
                                        ctx.cpu.set_data_register(DataRegister(0), 0x99);
                                        Ok(())
                                    },
                                );
                                Ok(())
                            },
                        );
                        Ok(())
                    },
                );
            }

            let mut out = Vec::new();
            let code = rt.run(&mut out, None).expect("run should succeed");

            assert_eq!(*order.borrow(), vec!["phase1", "phase2"]);
            assert_eq!(code, 0x99);
        }

        #[test]
        fn nested_trampoline_from_within_a_trampolined_library_call() {
            // subroutine1 (reached via TestOuter's trampoline) calls
            // TestInner, which -- instead of returning synchronously --
            // starts its *own* trampoline into subroutine3 before
            // returning. This exercises the pending stack's LIFO
            // discipline for real: subroutine1's own "resume here" entry
            // (pushed by its `jsr LVO_INNER(a6)`) sits *beneath*
            // TestInner's freshly pushed stub+entry, and TestInner's
            // continuation (continuation3) must run and be popped before
            // subroutine1 itself ever resumes. Deliberately not folded
            // into the "chained phases" test above: that one nests two
            // trampolines pushed by the *same* continuation, back to
            // back; this one nests a trampoline started from *inside*
            // another trampolined subroutine's own library call --
            // different stack shape, worth covering directly.
            let mut main_words = movea_test_lib_to_a6().to_vec();
            main_words.extend_from_slice(&jsr_disp16_a6(LVO_OUTER));
            main_words.push(RTS);

            // subroutine1: jsr LVO_INNER(a6) ; moveq #0x7E,d0 ; rts
            let mut sub1_words = jsr_disp16_a6(LVO_INNER).to_vec();
            sub1_words.push(moveq_d0(0x7E));
            sub1_words.push(RTS);
            // subroutine3: moveq #0x19,d0 ; rts (moveq sign-extends its
            // 8-bit immediate, so this stays clear of 0x80.. values,
            // unlike the 0x99 used elsewhere in this test via a direct
            // set_data_register write).
            let sub3_words = vec![moveq_d0(0x19), RTS];

            let entry = TRAP_TABLE_END;
            let sub1_addr = entry + (main_words.len() as u32) * 2;
            let sub3_addr = sub1_addr + (sub1_words.len() as u32) * 2;
            let mut all = main_words.clone();
            all.extend_from_slice(&sub1_words);
            all.extend_from_slice(&sub3_words);
            let mut mem = FlatMemory::new(0x2_0000);
            load_words(&mut mem, entry, &all);
            let mut rt = Runtime::new(
                M68kCpu::new(),
                mem,
                StartConfig {
                    entry,
                    load_end: sub3_addr + (sub3_words.len() as u32) * 2 + 64,
                    args: Vec::new(),
                    ..StartConfig::default()
                },
            );

            let order = Rc::new(RefCell::new(Vec::<(&'static str, u32)>::new()));

            {
                let order = order.clone();
                rt.table.register(
                    &mut rt.mem,
                    TEST_LIB_BASE,
                    LVO_INNER,
                    "testlib",
                    "TestInner",
                    move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                        let order = order.clone();
                        ctx.continuations.trampoline(
                            ctx.cpu,
                            ctx.mem,
                            sub3_addr,
                            move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                                let d0 = ctx.cpu.data_register(DataRegister(0));
                                order.borrow_mut().push(("continuation3", d0));
                                Ok(())
                            },
                        );
                        Ok(())
                    },
                );
            }
            {
                let order = order.clone();
                rt.table.register(
                    &mut rt.mem,
                    TEST_LIB_BASE,
                    LVO_OUTER,
                    "testlib",
                    "TestOuter",
                    move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                        let order = order.clone();
                        ctx.continuations.trampoline(
                            ctx.cpu,
                            ctx.mem,
                            sub1_addr,
                            move |ctx: &mut HandlerContext<'_, M68kCpu>| {
                                let d0 = ctx.cpu.data_register(DataRegister(0));
                                order.borrow_mut().push(("outer_continuation", d0));
                                ctx.cpu.set_data_register(DataRegister(0), 0xAB);
                                Ok(())
                            },
                        );
                        Ok(())
                    },
                );
            }

            let mut out = Vec::new();
            let code = rt.run(&mut out, None).expect("run should succeed");

            assert_eq!(
                *order.borrow(),
                vec![("continuation3", 0x19), ("outer_continuation", 0x7E)],
                "the inner trampoline's continuation must run (and be popped) \
                 before subroutine1 resumes and eventually reaches the outer \
                 continuation"
            );
            assert_eq!(code, 0xAB);
        }

        #[test]
        fn jumping_straight_to_the_stub_with_no_pending_continuation_is_a_loud_error() {
            // jmp CONTINUATION_STUB_ADDR.abs.l -- a guest that somehow
            // discovers and jumps to the internal stub address directly,
            // never having gone through ContinuationStack::trampoline.
            let words = [
                0x4EF9, // jmp abs.l
                (CONTINUATION_STUB_ADDR >> 16) as u16,
                CONTINUATION_STUB_ADDR as u16,
            ];
            let mut rt = runtime_with_program(&words);

            let mut out = Vec::new();
            let err = rt.run(&mut out, None).unwrap_err();
            match err {
                RuntimeError::Dispatch(DispatchError::EmptyContinuationStack { pc }) => {
                    assert_eq!(pc, CONTINUATION_STUB_ADDR);
                }
                other => panic!("expected EmptyContinuationStack, got {other:?}"),
            }
        }
    }

    // --- exec.library SetFunction ---

    /// `move.l Dsrc,Ddst` opcode (both data-register-direct).
    fn move_l_dn_dn(dst: u16, src: u16) -> u16 {
        0x2000 | (dst << 9) | src
    }

    /// `or.l Dsrc,Ddst` opcode (both data-register-direct; `<ea> OR
    /// Dn` form, `<ea>` = `Dsrc` direct).
    fn or_l_dn_dn(dst: u16, src: u16) -> u16 {
        0x8080 | (dst << 9) | src
    }

    /// Appends an `addi.l #imm,Dn` (3 words: opcode + hi + lo) to
    /// `words`.
    fn push_addi_l(words: &mut Vec<u16>, dn: u16, imm: u32) {
        words.push(0x0680 | dn);
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }

    /// Appends a `subi.l #imm,Dn` (3 words: opcode + hi + lo) to
    /// `words`.
    fn push_subi_l(words: &mut Vec<u16>, dn: u16, imm: u32) {
        words.push(0x0480 | dn);
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }

    #[test]
    fn set_function_patches_chains_through_and_restores() {
        // A from-scratch "library" (not one of the real registered
        // bases -- just some scratch memory far from the test program)
        // with one fake vector that sets D0 = 111. The program:
        //
        //  1. calls it directly -> D0 = 111 (D2), proving the baseline;
        //  2. SetFunction-patches it to a guest hook, saving the
        //     returned "old" pointer in D3;
        //  3. calls it again -> now runs the hook, which chains through
        //     D3 (jsr (a2)) to get 111 back, then adds 100 -> D0 = 211
        //     (D4), proving both the patch *and* chain-through work;
        //  4. SetFunction-restores it with D3;
        //  5. calls it a third time -> D0 = 111 again (D5), proving
        //     restore worked.
        //
        // Exit code is (D2-111)|(D4-211)|(D5-111): 0 iff every stage
        // produced exactly the expected value.
        let entry = TRAP_TABLE_END;
        let test_lib_base = entry + 0x2000;
        let test_lvo: i32 = 0;

        let mut words: Vec<u16> = Vec::new();
        push_movea_imm(&mut words, 6, EXEC_LIBRARY_BASE); // A6 = exec base
        push_movea_imm(&mut words, 1, test_lib_base); // A1 = our fake "library"

        push_jsr(&mut words, 1, test_lvo); // call original -> D0 = 111
        words.push(move_l_dn_dn(2, 0)); // D2 = D0

        push_movea_imm(&mut words, 0, 0); // A0 = funcOffset (0)
        let d0_patch_at = words.len();
        words.extend_from_slice(&[0x203C, 0, 0]); // D0 = hook (patched below)
        push_jsr(&mut words, 6, -420); // SetFunction -> D0 = old entry
        words.push(move_l_dn_dn(3, 0)); // D3 = D0 (old entry)

        push_jsr(&mut words, 1, test_lvo); // call again -> runs the hook
        words.push(move_l_dn_dn(4, 0)); // D4 = D0 (expect 211)

        push_movea_imm(&mut words, 0, 0); // A0 = funcOffset (0)
        words.push(move_l_dn_dn(0, 3)); // D0 = D3 (old entry) -- restore
        push_jsr(&mut words, 6, -420); // SetFunction -> restores original

        push_jsr(&mut words, 1, test_lvo); // call a third time -> back to original
        words.push(move_l_dn_dn(5, 0)); // D5 = D0 (expect 111 again)

        push_subi_l(&mut words, 2, 111);
        push_subi_l(&mut words, 4, 211);
        push_subi_l(&mut words, 5, 111);
        words.push(or_l_dn_dn(2, 4));
        words.push(or_l_dn_dn(2, 5));
        words.push(move_l_dn_dn(0, 2));
        words.push(RTS);

        // The hook itself: chain through the saved "old entry" (still in
        // D3), then add 100. Placed after the main program's own `rts`,
        // so it's only ever reached via the JMP SetFunction installs,
        // never by falling through.
        let hook_addr = entry + (words.len() as u32) * 2;
        words.push(movea_dn(2, 3)); // A2 = D3 (old entry)
        push_jsr(&mut words, 2, 0); // chain through -> D0 = 111
        push_addi_l(&mut words, 0, 100); // D0 += 100 -> 211
        words.push(RTS);

        words[d0_patch_at + 1] = (hook_addr >> 16) as u16;
        words[d0_patch_at + 2] = hook_addr as u16;

        let mut rt = runtime_with_program(&words);
        rt.table.register(
            &mut rt.mem,
            test_lib_base,
            test_lvo,
            "test.library",
            "Fake",
            |ctx: &mut HandlerContext<'_, M68kCpu>| {
                ctx.cpu.set_data_register(DataRegister(0), 111);
                Ok(())
            },
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "expected baseline 111, chained-hook 211, and restored 111"
        );
    }

    #[test]
    fn continuation_stub_pops_the_entry_pushed_by_the_task_that_hit_it_359() {
        // Task A trampolines, switches away mid-routine, task B
        // trampolines; A's routine then returns to the stub. It must get
        // A's continuation, not B's (newest) one.
        let mut cpu = M68kCpu::new();
        let mut mem = FlatMemory::new(0x1_0000);
        cpu.set_address_register(AddressRegister(7), 0x8000);
        let mut stack: ContinuationStack<M68kCpu> = ContinuationStack::new();
        let (a, b) = (0x1000u32, 0x2000u32);

        stack.set_owner(a);
        stack.trampoline(&mut cpu, &mut mem, 0x100, |_| Ok(()));
        stack.set_owner(b);
        stack.trampoline_now(&mut cpu, &mut mem, 0x200, |_| Ok(()));

        let (skip, _) = stack.pop_for(a).expect("A's entry");
        assert!(
            !skip,
            "A's was pushed by trampoline(), not trampoline_now()"
        );
        let (skip, _) = stack.pop_for(b).expect("B's entry");
        assert!(skip, "B's was pushed by trampoline_now()");
        assert!(stack.pop_for(a).is_none());
        assert!(stack.pop_for(b).is_none());
    }

    /// Test: dropping a removed task's continuations leaves nothing for a
    /// later task at the same address to pop, and keeps other tasks'
    /// entries (issue #461).
    #[test]
    fn dropping_a_removed_tasks_continuations_keeps_the_others() {
        let mut cpu = M68kCpu::new();
        let mut mem = FlatMemory::new(0x1_0000);
        cpu.set_address_register(AddressRegister(7), 0x8000);
        let mut stack: ContinuationStack<M68kCpu> = ContinuationStack::new();
        let (removed, other) = (0x1000u32, 0x2000u32);

        stack.set_owner(removed);
        stack.trampoline(&mut cpu, &mut mem, 0x100, |_| Ok(()));
        stack.set_owner(other);
        stack.trampoline(&mut cpu, &mut mem, 0x200, |_| Ok(()));
        stack.set_owner(removed);
        stack.trampoline(&mut cpu, &mut mem, 0x300, |_| Ok(()));

        stack.drop_owned_by(removed);

        assert!(stack.pop_for(removed).is_none());
        assert!(stack.pop_for(other).is_some());
    }

    // --- Disk images and their partition tables (issue #461) ---

    /// A directory of a test's own, removed when the test ends.
    struct DiskDir(PathBuf);

    impl DiskDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("volamos-diskrt-{tag}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            DiskDir(dir)
        }
    }

    impl Drop for DiskDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bare_runtime() -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, 0x4000, &[0x4E75u16]);
        Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: 0x4000,
                load_end: 0x4100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        )
    }

    /// Writes the `fixtures::disk` image to `dir`, with a byte of its first
    /// `PART` block flipped if `damage` is set, and returns its spec.
    fn rdb_image(dir: &DiskDir, damage: bool) -> crate::diskimage::DiskImageSpec {
        use crate::diskimage::BlockDevice as _;
        let mut dev = crate::rdbdisk::fixtures::disk(vec![]);
        if damage {
            let mut block = vec![0u8; 512];
            let part = (0..dev.total_blocks())
                .find(|&lba| {
                    dev.read_blocks(lba, &mut block).unwrap();
                    block[..4] == *b"PART"
                })
                .expect("a PART block");
            block[100] ^= 0xFF;
            dev.write_blocks(part, &block).unwrap();
        }
        let path = dir.0.join("disk.hdf");
        fs::write(&path, dev.bytes()).unwrap();
        crate::diskimage::DiskImageSpec::parse(&path.display().to_string()).unwrap()
    }

    /// An in-memory block device for `amiga-ffs` to format a partition on.
    struct PartMem(Vec<u8>);

    impl amiga_ffs::BlockSource for PartMem {
        type Error = std::convert::Infallible;
        fn block_size(&self) -> usize {
            512
        }
        fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
            let at = lba as usize * 512;
            buf.copy_from_slice(&self.0[at..at + 512]);
            Ok(())
        }
        fn block_count(&self) -> Option<u64> {
            Some(self.0.len() as u64 / 512)
        }
    }

    impl amiga_ffs::BlockSink for PartMem {
        type Error = std::convert::Infallible;
        fn block_size(&self) -> usize {
            512
        }
        fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), Self::Error> {
            let at = lba as usize * 512;
            self.0[at..at + 512].copy_from_slice(buf);
            Ok(())
        }
        fn block_count(&self) -> Option<u64> {
            Some(self.0.len() as u64 / 512)
        }
    }

    /// The RDB test disk with an FFS volume in each of its partitions, each
    /// holding a file named for it (`DH0` has `dh0.txt`), written to
    /// `dir/disk.hdf`; the partitions in `unformatted` are left blank.
    fn formatted_rdb_image(dir: &DiskDir, unformatted: &[&str]) -> std::path::PathBuf {
        formatted_rdb_image_of(
            dir,
            unformatted,
            &[
                ("DH0", 4, crate::rdbdisk::fixtures::DOS1),
                ("DH1", 2, crate::rdbdisk::fixtures::DOS1),
            ],
        )
    }

    /// [`formatted_rdb_image`] for partitions of the given names, sizes and types.
    fn formatted_rdb_image_of(
        dir: &DiskDir,
        unformatted: &[&str],
        specs: &[(&str, u64, u32)],
    ) -> std::path::PathBuf {
        use crate::diskimage::BlockDevice as _;
        let mut dev = crate::rdbdisk::fixtures::disk_of(specs, vec![]);
        let parts: Vec<(String, u64, u64)> = crate::rdbdisk::PartitionTable::read(&mut dev)
            .unwrap()
            .unwrap()
            .partitions()
            .iter()
            .map(|p| (p.name.clone(), p.start_lba, p.block_len))
            .collect();
        for (name, start, len) in parts {
            let ffs = specs
                .iter()
                .any(|&(n, _, t)| n == name && amiga_ffs::Variant::from_dostype(t).is_some());
            if unformatted.contains(&name.as_str()) || !ffs {
                continue;
            }
            let label = format!("Vol{name}");
            let opts =
                amiga_ffs::FormatOptions::new(amiga_ffs::Variant::Ffs, len, label.as_bytes());
            let mut pop =
                amiga_ffs::populate::Populator::new(PartMem(vec![0; len as usize * 512]), &opts)
                    .unwrap();
            let root = pop.root_lba();
            pop.create_file(
                root,
                format!("{}.txt", name.to_lowercase()).as_bytes(),
                &amiga_ffs::Metadata::new(),
                name.as_bytes(),
            )
            .unwrap();
            let image = pop.finish().unwrap().0;
            dev.write_blocks(start, &image).unwrap();
        }
        let path = dir.0.join("disk.hdf");
        fs::write(&path, dev.bytes()).unwrap();
        path
    }

    fn names_of(rt: &Runtime<M68kCpu>) -> Vec<String> {
        let mut names = rt.dos.device_volume_names();
        names.sort();
        names
    }

    /// Test: `mountall` mounts each filesystem partition under its drive
    /// name, and the guest reads a file out of each.
    #[test]
    fn mountall_mounts_every_partition_of_the_rdb_under_its_drive_name() {
        let dir = DiskDir::new("mountall");
        let path = formatted_rdb_image(&dir, &[]);
        let mut rt = bare_runtime();
        let spec = crate::diskimage::DiskImageSpec::parse(&format!("{},mountall", path.display()))
            .unwrap();
        let (_, warnings) = rt.add_disk_image(&spec).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(names_of(&rt), ["DH0", "DH1"]);

        let fh = rt.dos.open(
            &mut rt.heap,
            &mut rt.mem,
            "DH1:dh1.txt",
            crate::dosfile::MODE_OLDFILE,
        );
        let fh = crate::guestmem::addr_from_bptr(fh.expect("a file on the second partition"));
        assert_eq!(rt.dos.read(fh, 16).unwrap(), b"DH1");
    }

    /// Test: a partition that isn't a formatted filesystem is reported and
    /// the others still mount.
    #[test]
    fn mountall_skips_a_partition_it_cannot_mount_with_a_warning() {
        let dir = DiskDir::new("mountall-blank");
        let path = formatted_rdb_image(&dir, &["DH1"]);
        let mut rt = bare_runtime();
        let spec = crate::diskimage::DiskImageSpec::parse(&format!("{},mountall", path.display()))
            .unwrap();
        let (_, warnings) = rt.add_disk_image(&spec).unwrap();
        assert_eq!(names_of(&rt), ["DH0"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("DH1"), "{warnings:?}");
    }

    /// Test: a partition of another filesystem (PFS3 here) and ones whose
    /// names can't be volume names are each said to be skipped.
    #[test]
    fn mountall_says_why_it_leaves_a_partition_out() {
        let dir = DiskDir::new("mountall-skips");
        let pfs3 = 0x5046_5303;
        let path = formatted_rdb_image_of(
            &dir,
            &[],
            &[
                ("DH0", 4, crate::rdbdisk::fixtures::DOS1),
                ("DH1", 2, pfs3),
                ("dh0", 2, crate::rdbdisk::fixtures::DOS1),
            ],
        );
        let mut rt = bare_runtime();
        let spec = crate::diskimage::DiskImageSpec::parse(&format!("{},mountall", path.display()))
            .unwrap();
        let (_, warnings) = rt.add_disk_image(&spec).unwrap();
        assert_eq!(names_of(&rt), ["DH0"]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("DH1") && warnings[0].contains("isn't OFS or FFS"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("dh0") && warnings[1].contains("already called"),
            "{warnings:?}"
        );
    }

    /// Test: with nothing to mount it is an error, and so is a disk with no
    /// partition table.
    #[test]
    fn mountall_with_nothing_to_mount_is_an_error() {
        let dir = DiskDir::new("mountall-none");
        let path = formatted_rdb_image(&dir, &["DH0", "DH1"]);
        let spec = crate::diskimage::DiskImageSpec::parse(&format!("{},mountall", path.display()))
            .unwrap();
        let err = bare_runtime().add_disk_image(&spec).unwrap_err();
        assert!(err.contains("no partition it could mount"), "{err}");

        let plain = dir.0.join("plain.adf");
        fs::write(&plain, vec![0u8; 512 * 64]).unwrap();
        let spec = crate::diskimage::DiskImageSpec::parse(&format!("{},mountall", plain.display()))
            .unwrap();
        let err = bare_runtime().add_disk_image(&spec).unwrap_err();
        assert!(err.contains("needs a disk with a partition table"), "{err}");
    }

    /// Test: an image with a healthy partition table is attached with
    /// nothing to say about it.
    #[test]
    fn a_disk_image_with_a_healthy_table_attaches_without_a_warning() {
        let dir = DiskDir::new("healthy");
        let (unit, warnings) = bare_runtime()
            .add_disk_image(&rdb_image(&dir, false))
            .unwrap();
        assert_eq!(unit, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// Test: a table that cannot be read is reported, and the disk is
    /// attached all the same: the guest's partitioning tool is how it gets
    /// repaired.
    #[test]
    fn a_damaged_partition_table_is_reported_and_the_disk_is_still_attached() {
        let dir = DiskDir::new("damaged");
        let mut rt = bare_runtime();
        let (unit, warnings) = rt.add_disk_image(&rdb_image(&dir, true)).unwrap();
        assert_eq!(unit, 0, "attached");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("partition table can't be read")
                && warnings[0].to_lowercase().contains("checksum")
                && warnings[0].contains("disk.hdf"),
            "{warnings:?}"
        );
    }
}
