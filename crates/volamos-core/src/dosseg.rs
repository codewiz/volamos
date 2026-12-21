//! `dos.library` `LoadSeg`/`UnLoadSeg` (real `BPTR` seglist loading into
//! guest memory) and `SystemTagList`/`Execute` (Phase 3 stage 7).
//!
//! # Seglist memory layout
//!
//! A real AmigaOS "seglist" is a singly-linked chain of memory blocks, one
//! per hunk of the loaded executable. Each block is laid out, per the
//! documented AmigaOS convention, as:
//!
//! ```text
//!   addr + 0   ULONG  seg_length   total length of THIS allocation, in
//!                                  bytes (header included)
//!   addr + 4   BPTR   next_seg     BPTR of the next segment's `next_seg`
//!                                  field, or 0 for the last segment
//!   addr + 8   ...    payload      the hunk's own code/data/bss content
//! ```
//!
//! The `BPTR` a caller holds for a segment -- what [`LoadSeg`] returns in
//! `D0`, what's stored at the *previous* segment's `next_seg` field, and
//! what `UnLoadSeg`/`InternalUnLoadSeg` take as input -- points at the
//! `next_seg` field itself (`addr + 4`, i.e. `bptr_from_addr(addr + 4)`),
//! not at `addr`. This is the real AmigaOS convention (`BPTR seg =
//! LoadSeg(...)`; the *executable code* starts at `(char *)BADDR(seg) +
//! sizeof(BPTR)`, i.e. four bytes past what the BPTR addresses, which is
//! itself four bytes past the allocation's true start where `seg_length`
//! lives) -- not a simplification this runtime invented. [`SEG_HEADER_SIZE`]
//! (8) is `addr`-to-payload; the BPTR-to-payload distance is 4 (just
//! `next_seg`'s own width), matching `(char*)BADDR(seg) + 4`.
//!
//! [`build_seglist`] allocates each hunk as its own [`GuestHeap`] block
//! (via [`GuestHeap::alloc`]), writes `seg_length` as whatever
//! [`GuestHeap::size_of_live_alloc`] reports back for that block (the
//! *actual*, possibly-4-byte-rounded-up allocation size -- not the raw
//! `8 + reserved_size` request), copies in the hunk's code/data content
//! (zero-filling `BSS`, matching [`crate::loader::load`]'s own
//! zero-fill), and applies every `RELOC32` fixup against the *payload*
//! address of the target hunk (i.e. `alloc_addr + SEG_HEADER_SIZE`, not
//! the allocation's own start) -- the same "add the target's load address
//! to whatever addend is already there" semantics
//! [`crate::loader::load`] uses, just relative to a per-hunk heap
//! allocation instead of one contiguous placement. The entry point (the
//! address a real `RunCommand`/`CreateProc` would jump to) is the first
//! segment's payload address; this module doesn't itself execute
//! anything (`LoadSeg` never does, on real AmigaOS either -- it just
//! loads), so [`SegList::entry`] exists for tests/future callers to read,
//! not because any handler here consumes it.
//!
//! # State tracking: [`DosState::seglists`]
//!
//! [`crate::dosfile::DosState`] gains a `seglists: HashMap<u32, Vec<u32>>`
//! field (declared in `dosfile.rs`, per that module's own "fields here,
//! methods in the sibling module" convention already used for T11's
//! locks/`ExNext` state) mapping a live seglist's first-segment `BPTR`
//! (exactly the `D0` value [`LoadSeg`] returned, and so exactly the value
//! a guest passes back to `UnLoadSeg`) to every segment's guest-heap
//! *allocation address* (not `BPTR`) in load order. [`DosState::
//! unload_seg`] uses this to free every segment's `GuestHeap` block
//! directly, without needing to re-walk the guest-memory `next_seg` chain
//! (which would also work, since the chain is real guest-visible state,
//! but the host-side map is simpler and cheaper, and gives `UnLoadSeg` a
//! ready "is this actually a live seglist?" check for its bug-catching
//! posture below).
//!
//! # Overlay executables
//!
//! `LoadSeg`ing a [`HunkFile`] whose [`HunkFile::overlay`] is `Some`
//! (see `crate::loader`'s module docs for the on-disk format, ground-
//! truthed against a real `SLink`-linked overlay binary) needs more than
//! [`build_seglist`]:
//!
//! - The `struct OverlayHeader` at the very start of hunk 0's payload
//!   (`oh_Jump`/`oh_Magic`/`oh_FileHandle`/`oh_OVTab`/`oh_Segments`/
//!   `oh_GV`, per the AmigaDOS Manual) needs its four loader-filled
//!   fields patched with real values -- this is what makes the overlay
//!   manager (guest code shipped inside hunk 0) able to load further
//!   nodes on demand.
//! - A *global* segment table (`oh_Segments`, one `BPTR` slot per hunk
//!   across the whole tree, sized from [`loader::OverlayInfo::
//!   total_hunks`]) has to live in guest memory, since overlay nodes
//!   loaded later need to land in the *same* array the root's own hunks
//!   populated, so relocations in later nodes can resolve against
//!   already-resident ancestor hunks.
//! - The `name`d file has to stay open for the program's lifetime (the
//!   overlay manager `Seek`s and re-reads it every time it loads a node)
//!   -- unlike a plain `LoadSeg`, which never needs the bytes again once
//!   the seglist is built. [`DosState::load_seg`] opens it through the
//!   ordinary [`DosState::open`] machinery (not a bare host `File`) so
//!   the resulting `BPTR` is a real, `Seek`/`Read`-able guest
//!   `FileHandle` the manager's own `Seek()` calls resolve through
//!   normally.
//!
//! [`DosState::overlay_roots`] (declared in `dosfile.rs`, per that
//! module's own convention) tracks all of this per overlay-root load,
//! keyed by the `oh_Segments` `BPTR` -- exactly the value the overlay
//! manager passes back as `D2` on every subsequent `LoadSeg(NULL, table,
//! fh)` call, per the documented calling convention (confirmed against
//! the real manager's own compiled code: `D1 = 0`, `D2 = oh_Segments`,
//! `D3 = oh_FileHandle`). [`loadseg_handler`] detects `D1 == 0` and
//! routes to [`DosState::load_overlay_node`] instead of the ordinary
//! named-file path.
//!
//! [`DosState::load_overlay_node`] re-reads the *whole* host file (rather
//! than tracking a live cursor into the already-open `FileHandle`) each
//! time it loads a node: it only needs to know the current file position
//! (read via [`DosState::seek`] with a zero-delta `OFFSET_CURRENT`
//! `Seek`, matching what the manager itself just did before calling
//! `LoadSeg`) and [`loader::parse_overlay_node`] wants a byte slice, not
//! a stream -- simpler than threading incremental reads through, at the
//! cost of one redundant full-file read per node load. Revisit if a
//! corpus binary's overlay tree is large/deep enough for that to matter.
//!
//! An overlay root read off a volume held in a disk image (issue #461) has
//! no host file to re-read: its bytes are kept ([`OverlaySource::Image`])
//! and the manager's `FileHandle` is a device file handle, whose `Seek`
//! reports the node's offset exactly as a host handle's does. A nested
//! `System()`/`Execute()` run loads an overlay root the same way
//! ([`crate::dispatch::Runtime::load_top_level_program`] and
//! `load_top_level_device_program`) instead of flat, whether the file is on
//! the host or an image.
//!
//! **`UnLoadSeg` on overlay executables.** A node returned by an
//! overlay-continuation `LoadSeg` is a seglist of its own
//! ([`DosState::overlay_nodes`] records which root and hunks it covers), so
//! the manager can `UnLoadSeg` it when a sibling displaces it; its hunks
//! then stop being relocation targets. `UnLoadSeg` on the *root* does what
//! real `UnLoadSeg` does on seeing the `0xABCD` magic (AmigaDOS Manual
//! section 1.4.8): it also frees every node still loaded, the
//! `oh_Segments` array and the `oh_OVTab` copy, and closes `oh_FileHandle`
//! ([`DosState::overlay_root_tables`] maps the root's first segment to its
//! table). Before issue #360 only the root's own segments were freed, and
//! a node `UnLoadSeg` aborted the run as an unknown seglist.
//!
//! # `UnLoadSeg`: loud failure on an unknown seglist
//!
//! Real `UnLoadSeg` trusts its argument -- an unknown/already-freed BPTR
//! is undefined behavior. Per this runtime's bug-catching posture
//! (matching `execmem.rs`'s `FreeMem` size-mismatch check, see that
//! module's docs), [`DosState::unload_seg`] fails loudly
//! ([`DispatchError::HandlerFailed`], aborting the run) rather than
//! silently no-opping or corrupting the heap, if `bptr` isn't a key in
//! `seglists` -- except for `bptr == 0`, which is a *documented* legal
//! no-op (matching real `UnLoadSeg(0)`, and every other `0`/`NULL`
//! BPTR-taking call in this codebase, e.g. `UnLock(0)`).
//!
//! Real `UnLoadSeg`'s own Autodoc return type is effectively void (no
//! caller-visible contract on `D0`); this implementation writes AmigaOS
//! `BOOL` `TRUE` (`0xFFFFFFFF`) to `D0` on success anyway, matching this
//! codebase's own `DOSTRUE`/`DOSFALSE` convention for every other
//! success/failure dos.library call (`Close`, ...) -- a documented,
//! harmless choice since no real caller depends on `UnLoadSeg`'s return
//! value, not an attempt to match an ABI contract that doesn't exist.
//!
//! # `System()`/`Execute()` architecture: a host-side runner hook
//!
//! `System()`/`SystemTagList()`/`Execute()` need to run *another* guest
//! program to completion and report back its result -- effectively a
//! nested [`crate::dispatch::Runtime`] invocation. That's awkward to do
//! generically from inside a [`crate::dispatch::LibraryHandler`]: a
//! handler is generic over `C: Cpu` (via [`HandlerContext`]), but
//! building a *new* `Runtime<C>` needs a fresh `C` and a fresh
//! `C::Memory`, and `Cpu` has no "make me a new one" constructor
//! requirement -- baking one in would burden every other, unrelated `Cpu`
//! implementation (e.g. a future `r68k` backend, per `docs/plan.md`'s own
//! T2 note) with a concern only this one call family needs.
//!
//! So, per `docs/plan.md`'s own suggested design (option (b), "route
//! through a host-side callback"): [`DosState::system_runner`] is an
//! `Option<Box<dyn FnMut(&SystemRequest) -> i32>>` -- deliberately *not*
//! generic over `C`, since a plain closure only needs to know how to run
//! a resolved host path to completion and hand back an exit code, not
//! anything about the *calling* program's own CPU backend. A CLI (never
//! library code) installs one via [`crate::dispatch::Runtime::
//! set_system_runner`] after constructing its `Runtime`; the closure it
//! installs is free to build a brand-new `M68kCpu`/`FlatMemory`/`Runtime`
//! internally (sharing whatever `Vfs` configuration the CLI was given)
//! and actually run the nested program. `crates/volamos/src/main.rs`
//! does exactly this: `run_nested_program` builds a fresh `Runtime` (a full
//! separate guest address space), loads `req.resolved_program_host_path` into
//! it as a seglist with [`crate::dispatch::Runtime::load_top_level_program`]
//! -- this module's own [`build_seglist`] framing, as `LoadSeg` makes it and
//! as the top-level program is loaded too (issue #680) -- and runs it to
//! completion, writing to `std::io::stdout()`
//! directly rather than threading the parent run's `out` sink through
//! (see the next section for why).
//!
//! In a library-only context (no CLI, e.g. `volamos-core`'s own unit
//! tests) no runner is ever installed, so `System`/`Execute` always take
//! the "couldn't run" path below -- this is a deliberate, documented
//! choice per `docs/plan.md`: a guest program can legitimately handle a
//! failed `System()` (many real programs check its return value), so
//! failing cleanly with an `IoErr()` rather than aborting the whole
//! [`crate::dispatch::Runtime::run`] loud-failure-style (the way
//! `UnLoadSeg` does above for a *host-side bug*, as opposed to this being
//! an entirely expected, guest-visible outcome) is the more defensible
//! choice; see [`DosState::resolve_and_run`].
//!
//! # Scope cuts (documented, not silent)
//!
//! - **`SYS_Asynch` is the exception** (issue #264): it starts the
//!   command as a process inside the *calling* runtime instead, with real
//!   `SYS_Input`/`SYS_Output`/`SYS_Error` redirection and `NP_ExitCode`
//!   -- see [`start_system_child`]. The two paths differ because a pipe
//!   shared with the command must live in one address space. The scope
//!   cut below still holds for the synchronous path.
//! - **Input/output redirection**: `Execute`'s `D2`/`D3` (input/output
//!   `BPTR`s) and `SystemTagList`'s tag list (`D2`, e.g. `SYS_Input`/
//!   `SYS_Output`) are read off the guest registers (so a well-behaved
//!   caller's calling convention isn't violated) but never acted on. A
//!   nested program's output goes to the same place the *parent* CLI
//!   process's own stdout goes (`std::io::stdout()`, opened fresh inside
//!   the runner closure) -- not to whatever `out` sink the *parent guest
//!   program's* `Runtime::run` call happened to be given (e.g. a `Vec<u8>`
//!   a test is capturing into), since the runner closure has no access to
//!   that mid-run borrow. For the CLI's normal case (`out` *is*
//!   `stdout()`), this is behaviourally identical to real redirection-less
//!   `System()`; the only place it's observably different is a test that
//!   captures a parent run's output into an in-memory buffer and expects
//!   a nested program's output to show up there too -- it won't. Revisit
//!   if a corpus binary needs real `SYS_Input`/`SYS_Output`/`Execute`
//!   redirection.
//! - **`System()`'s exit code vs. `Execute()`'s success flag**: real
//!   `System()` returns the invoked command's own return code (or a
//!   negative value on failure to invoke it at all); real `Execute()`
//!   returns a `BOOL` -- whether the command was *successfully invoked*,
//!   independent of what it returned. [`DosState::system`]/[`DosState::
//!   execute`] implement exactly that split on top of the same shared
//!   [`DosState::resolve_and_run`].
//!
//! # `RunCommand()`: an overlay, not a nested `Runtime` (issues #8/#156)
//!
//! `RunCommand(seg, stack, paramptr, paramlen)` is **not** implemented on
//! [`DosState::system_runner`] above, unlike `System()`/`Execute()` --
//! and deliberately so. Real `RunCommand` runs a `LoadSeg`ed seglist as a
//! subroutine *in the calling process*: same task, same CPU register
//! state (the FPU's `FPCR`/`FPSR` included -- the child starts with
//! whatever the parent last left in them, and the parent gets back
//! whatever the child left), same address space, just a fresh stack and
//! `A0`/`D0` loaded with the caller's `argptr`/`argsize` verbatim (no
//! reformatting, same convention [`crate::dispatch::StartConfig::
//! raw_command_line`] documents). A brand-new `Runtime`/`CpuCore` -- what
//! `System()`/`Execute()` correctly use, since those really do spawn
//! independent processes on real hardware -- would always hand the child
//! a *fresh* `CpuCore` (zeroed `FPCR`/`FPSR` from construction) and never
//! let anything it does propagate back, which is exactly backwards for
//! `RunCommand`.
//!
//! [`run_command_handler`] gets this for free, on the *same* `ctx.cpu`/
//! `ctx.mem` the caller is already running on, via
//! [`crate::dispatch::ContinuationStack::trampoline`] -- the same
//! guest-subroutine-callout primitive the library/device-loading plan's
//! L3 `OpenLibrary` `initFunc`/`Open` sequence uses. The seglist is
//! already sitting in guest memory, relocated and ready (every segment's
//! allocation address is in [`DosState::seglists`], populated by
//! [`DosState::load_seg`]/[`build_seglist`]) -- no re-read from disk, no
//! separate address space, nothing [`DosState::system_runner`] needs to
//! know about at all. The handler:
//!
//! 1. Resolves the entry point from `seglists[seg][0] + `[`SEG_HEADER_SIZE`]
//!    (the first segment's payload address -- exactly [`SegList::entry`]'s
//!    own formula).
//! 2. Carves a fresh stack region of `stack` bytes (clamped to
//!    [`crate::guestmem::MIN_STACK_SIZE`], matching
//!    [`crate::dispatch::Runtime::new`]'s own clamp) from the *caller's*
//!    [`GuestHeap`], saving the current task's `A7`/`tc_SPLower`/
//!    `tc_SPUpper`/`pr_Arguments`/[`DosState::input_buf`]/`input_pos`/
//!    `A6` first --
//!    same bookkeeping [`crate::exectask`]'s `StackSwap` handler already
//!    does for the same reason (a stack swap entirely within one
//!    `FlatMemory`, no new `Task` needed, since `RunCommand` overlays the
//!    *same* task).
//! 3. Points the task's stack bounds and `A0`/`D0`/`A6` at the new
//!    region/the caller's own `paramptr`/`paramlen` (not a copy -- real
//!    `RunCommand` never copies the buffer either), and trampolines to
//!    the entry point.
//! 4. The continuation (run once the invoked command's own final `rts`
//!    returns, via the trampoline's stub trap) reads `D0` as the exit
//!    code, restores every saved register/field, frees the stack
//!    region, and writes the exit code to `D0` for `RunCommand`'s own
//!    caller.
//!
//! `FPCR`/`FPSR` need no explicit save/restore at all: they're plain
//! `CpuCore` fields nothing else in this codebase ever touches, so simply
//! never constructing a fresh core is sufficient -- see issue #156's own
//! repro, which is exactly this.
//!
//! An unknown `seg` (never `LoadSeg`ed, or already `UnLoadSeg`ed) fails
//! cleanly with `IoErr(`[`ERROR_OBJECT_NOT_FOUND`]`)` and `D0 = -1`, the
//! same bucket [`DosState::resolve_and_run`] uses for `System()`/
//! `Execute()` -- a guest `RunCommand` call failing to invoke anything at
//! all is an expected, guest-visible outcome, not a host-side bug.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::ERROR_OBJECT_NOT_FOUND;
#[cfg(test)]
use crate::dosfile::OFFSET_BEGINNING;
use crate::dosfile::{
    DosState, ERROR_FILE_NOT_OBJECT, ERROR_INVALID_COMPONENT_NAME, ERROR_NO_FREE_STORE,
    MODE_OLDFILE, OFFSET_CURRENT, map_io_error, map_vfs_error,
};
use crate::dospattern::ERROR_LINE_TOO_LONG;
use crate::exectask::{PR_ARGUMENTS_OFFSET, PR_RETURNADDR_OFFSET, TC_SPLOWER, TC_SPUPPER};
use crate::guestmem::{
    GuestHeap, GuestHeapError, MIN_STACK_SIZE, addr_from_bptr, bptr_from_addr, guest_name,
    read_c_string,
};
use crate::loader::{self, HunkFile};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;
use crate::vfs::ResolveMode;

/// `Close`/boolean-success convention (see [`crate::dosfile`]'s own
/// copy): AmigaOS `BOOL` true is `-1` (`0xFFFFFFFF`), not `1`.
const DOSTRUE: u32 = 0xFFFF_FFFF;
/// `Close`/boolean-failure convention.
const DOSFALSE: u32 = 0;

/// Bytes of header (`seg_length` + `next_seg`) preceding every segment's
/// payload -- see the module docs' "Seglist memory layout" section. The
/// `BPTR` a caller actually holds addresses `SEG_HEADER_SIZE - 4` bytes
/// into this (just past `seg_length`), not the allocation's own start.
///
/// `pub(crate)` (not just module-private): [`crate::execlib::
/// find_resident`] walks this same BPTR chain by this same framing, and
/// reuses this constant rather than duplicating the magic number.
pub(crate) const SEG_HEADER_SIZE: u32 = 8;
/// Byte offset of `next_seg` within a segment allocation -- also where a
/// segment's `BPTR` points (`bptr_from_addr(alloc_addr + NEXT_SEG_OFFSET)`).
/// `pub(crate)` for the same reason as [`SEG_HEADER_SIZE`].
pub(crate) const NEXT_SEG_OFFSET: u32 = 4;

/// The in-guest-memory result of [`build_seglist`]: where execution would
/// begin (the first segment's payload address -- see the module docs;
/// unused by [`LoadSeg`] itself, kept for tests/future callers), the
/// `BPTR` a caller holds (`LoadSeg`'s `D0`, `UnLoadSeg`'s `D1`), and every
/// segment's allocation address in load order (for
/// [`DosState::unload_seg`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegList {
    /// Guest address of the first instruction of the first segment.
    pub entry: u32,
    /// The `BPTR` identifying this seglist (points at the first
    /// segment's `next_seg` field).
    pub first_bptr: u32,
    /// Every segment's guest-heap allocation address, in load order
    /// (index 0 is the first/entry segment).
    pub alloc_addrs: Vec<u32>,
}

/// Allocates the block for one hunk (`total` bytes, header included)
/// from the kind of memory the hunk asks for ([`loader::HunkMemory`]), as
/// real `LoadSeg` does with `AllocMem`. A "prefers fast" hunk falls back
/// to any memory when there is no fast RAM; a chip hunk, or one with
/// explicit extended attributes, does not fall back (the request fails,
/// exactly as `AllocMem` would return `NULL`). Shared by every site that
/// allocates hunks (`LoadSeg`, overlay nodes), so none can forget the
/// flags.
fn alloc_hunk(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    total: u32,
    memory: loader::HunkMemory,
) -> Result<u32, GuestHeapError> {
    // Sized and aligned as `AllocMem` makes a block (a multiple of 8 bytes, on
    // an 8-byte boundary): the segment is one, and a program that frees it
    // (an executable packer's stub frees its own unpacker segment) gives
    // `FreeMem` the `seg_length` it finds there, which has to be that size.
    let size = total
        .checked_next_multiple_of(crate::execmem::MEMBLOCKSIZE)
        .ok_or(GuestHeapError::OutOfMemory {
            requested: u32::MAX,
            available: 0,
        })?;
    let wanted = crate::execmem::placement(memory.requirements());
    let block = crate::execmem::MEMBLOCKSIZE;
    match heap.alloc_aligned_for(mem, size, total, wanted, block) {
        Err(_) if memory.is_preference() => heap.alloc_aligned_for(mem, size, total, 0, block),
        other => other,
    }
}

/// What `LoadSeg` loaded, kept so that a PC in it can be named in a report
/// (issue #648): the sanitizer's violations are printed at exit, after a
/// short-lived child, or a library's init, may be long gone. The main program
/// is resolved first, through its own [`loader::LoadResult`] (it is recorded
/// here too, and is named from here only when that finds nothing); this is
/// every other image, a child started with `System()`, a disk library or
/// device, anything `LoadSeg`ed by hand.
///
/// An image stays after `UnLoadSeg` (marked not live), up to
/// [`MAX_IMAGES`] of the newest, the oldest not live one going first; a PC
/// resolves to a live image first, else the newest that covered it, since the
/// heap hands the same addresses out again. Only the layout and the debug and
/// symbol blocks are kept, not the code and data. Overlay executables are not
/// recorded (their nodes land one at a time).
pub(crate) struct LoadedImage {
    /// The name `LoadSeg` was given (an Amiga path), or the host path of a
    /// file loaded by path (a command found through the command path).
    name: String,
    /// Kept for its symbol and `LINE` blocks.
    file: std::rc::Rc<HunkFile>,
    /// Where each hunk's payload starts, in guest memory.
    payload_addrs: Vec<u32>,
    /// The seglist's `BPTR`, to find the image again at `UnLoadSeg`.
    seglist: u32,
    live: bool,
}

/// How many [`LoadedImage`]s are kept; the oldest go first.
const MAX_IMAGES: usize = 256;

/// Where a PC is, in an image `LoadSeg` loaded: see [`DosState::locate_image_pc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLocation {
    /// The image's name.
    pub image: String,
    /// Which hunk of it, from 0.
    pub hunk: usize,
    /// The offset in that hunk.
    pub offset: u32,
    /// `file:line` or `symbol+offset`, if the image has debug info for it.
    pub location: Option<loader::Location>,
}

/// Allocates one [`GuestHeap`] block per hunk in `file`, writes each
/// segment's header (`seg_length`/`next_seg`) and payload (code/data
/// verbatim, `BSS` zero-filled), chains them via `next_seg`, and applies
/// every `RELOC32` fixup against the *payload* addresses -- see the
/// module docs for the exact layout and relocation semantics.
///
/// On an allocation failure partway through, every segment already
/// allocated for this call is freed before returning
/// [`GuestHeapError::OutOfMemory`], so a failed `LoadSeg` doesn't leak
/// heap space.
pub(crate) fn build_seglist(
    file: &HunkFile,
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
) -> Result<SegList, GuestHeapError> {
    debug_assert!(
        !file.hunks.is_empty(),
        "loader::parse never returns a HunkFile with zero hunks (LoadError::NoHunks instead)"
    );

    // Pass 1: allocate every segment, tracking both its allocation
    // address and its payload address (alloc + SEG_HEADER_SIZE).
    let mut alloc_addrs: Vec<u32> = Vec::with_capacity(file.hunks.len());
    for hunk in &file.hunks {
        // Checked, not wrapping: a hunk's declared `reserved_size` comes
        // straight from the file's own (attacker-controllable) header
        // size table, unbounded above beyond fitting in a u32 longword
        // count. A wrapping add here would allocate far too little
        // while the zero-fill loop below still walks the full,
        // un-wrapped `reserved_size` -- corrupting whatever heap
        // allocation happens to sit after the real, tiny block. Treat
        // an overflow exactly like "doesn't fit": there is no amount of
        // real guest RAM that could satisfy a request this large
        // anyway.
        let Some(total) = u64::from(SEG_HEADER_SIZE)
            .checked_add(hunk.reserved_size as u64)
            .and_then(|total| u32::try_from(total).ok())
        else {
            for &addr in &alloc_addrs {
                let _ = heap.free(addr);
            }
            return Err(GuestHeapError::OutOfMemory {
                requested: u32::MAX,
                available: 0,
            });
        };
        let allocated = alloc_hunk(heap, &mut *mem, total, hunk.memory);
        match allocated {
            Ok(addr) => alloc_addrs.push(addr),
            Err(e) => {
                // Unwind: free everything allocated so far for this
                // LoadSeg attempt so a failure doesn't leak heap space.
                for &addr in &alloc_addrs {
                    let _ = heap.free(addr);
                }
                return Err(e);
            }
        }
    }
    let payload_addrs: Vec<u32> = alloc_addrs
        .iter()
        .map(|&a| a.wrapping_add(SEG_HEADER_SIZE))
        .collect();

    // Pass 2: write each segment's header and payload content, and chain
    // next_seg to the following segment's BPTR (0 for the last one).
    for (i, hunk) in file.hunks.iter().enumerate() {
        let alloc_addr = alloc_addrs[i];
        let payload_addr = payload_addrs[i];

        let seg_length = heap
            .size_of_live_alloc(alloc_addr)
            .unwrap_or(SEG_HEADER_SIZE.wrapping_add(hunk.reserved_size as u32));
        mem.write_u32(alloc_addr, seg_length);

        let next_bptr = alloc_addrs
            .get(i + 1)
            .map(|&next_addr| bptr_from_addr(next_addr.wrapping_add(NEXT_SEG_OFFSET)))
            .unwrap_or(0);
        mem.write_u32(alloc_addr.wrapping_add(NEXT_SEG_OFFSET), next_bptr);

        match hunk.kind {
            loader::HunkKind::Code | loader::HunkKind::Data => {
                for (off, &byte) in hunk.data.iter().enumerate() {
                    mem.write_u8(payload_addr.wrapping_add(off as u32), byte);
                }
                for off in hunk.data.len()..hunk.reserved_size {
                    mem.write_u8(payload_addr.wrapping_add(off as u32), 0);
                }
            }
            loader::HunkKind::Bss => {
                for off in 0..hunk.reserved_size {
                    mem.write_u8(payload_addr.wrapping_add(off as u32), 0);
                }
            }
        }
    }

    // Pass 3: relocations, against payload addresses (not allocation
    // addresses -- the hunk's own content, and hence its relocation
    // offsets, starts at the payload, exactly matching
    // crate::loader::load's own semantics relative to its (differently
    // placed) hunk base addresses).
    for (i, hunk) in file.hunks.iter().enumerate() {
        for reloc in &hunk.relocs {
            let loc = payload_addrs[i].wrapping_add(reloc.offset);
            let target_addr = payload_addrs[reloc.target_hunk];
            let existing = mem.read_u32(loc);
            mem.write_u32(
                loc,
                existing.wrapping_add(reloc_addend(reloc.kind, target_addr, loc)),
            );
        }
    }

    Ok(SegList {
        entry: payload_addrs[0],
        first_bptr: bptr_from_addr(alloc_addrs[0].wrapping_add(NEXT_SEG_OFFSET)),
        alloc_addrs,
    })
}

// --- Overlay executables (HUNK_OVERLAY) -- see the module docs. ---

/// Byte offsets of the loader-filled fields within `struct
/// OverlayHeader`, relative to the start of hunk 0's payload -- see the
/// AmigaDOS Manual's "Overlay File Format" section (ground-truthed
/// against a real overlay executable's disassembled manager, which reads
/// every one of these at exactly these offsets).
mod overlay_header {
    /// `oh_Magic`: must already hold `0x0000ABCD` in the file itself
    /// (not loader-filled, but checked as a sanity guard before writing
    /// the fields after it).
    pub(super) const MAGIC_OFFSET: u32 = 4;
    pub(super) const MAGIC_VALUE: u32 = 0x0000_ABCD;
    pub(super) const FILE_HANDLE_OFFSET: u32 = 8;
    pub(super) const OVTAB_OFFSET: u32 = 0x0c;
    pub(super) const SEGMENTS_OFFSET: u32 = 0x10;
    pub(super) const GV_OFFSET: u32 = 0x14;
}

/// Where an overlay root's file is read from when the manager asks for
/// another node.
#[derive(Debug, Clone)]
enum OverlaySource {
    /// A host file, read again each time.
    Host(PathBuf),
    /// A file read off a volume held in a disk image (issue #461), kept
    /// whole: there is no host file to read again. The manager's own
    /// `FileHandle` is a device file handle that `Seek`s in the image.
    Image(std::rc::Rc<Vec<u8>>),
}

/// Live state for one `LoadSeg`ed overlay root, keyed (in
/// [`DosState::overlay_roots`]) by the `BPTR` of its `oh_Segments` array
/// -- see the module docs.
#[derive(Debug)]
pub struct OverlayRootState {
    /// Where the file's bytes come from on every subsequent node load (see
    /// the module docs for why this re-reads rather than tracking a live
    /// cursor).
    source: OverlaySource,
    /// Guest address of the `oh_Segments` array's first slot (not its
    /// `BPTR` -- the map key already carries that).
    segments_array_addr: u32,
    /// Guest address of the `oh_OVTab` copy of the `HUNK_OVERLAY` payload,
    /// freed (with the array above and the file handle) when the root is
    /// unloaded.
    ovtab_addr: u32,
    /// `BPTR` of the `FileHandle` recorded as `oh_FileHandle`, closed when
    /// the root is unloaded (the AmigaDOS Manual's section 1.4.8).
    file_handle_bptr: u32,
    /// How many hunks the root has (the first `root_hunks` entries of
    /// [`Self::payload_addrs`]): a node cannot be loaded over them.
    root_hunks: usize,
    /// Every hunk's payload address across the whole tree, by *global*
    /// hunk index -- `None` for a not-yet-loaded overlay node's hunks.
    /// Used to resolve `RELOC32` targets in later-loaded nodes that
    /// reference already-resident ancestor hunks.
    payload_addrs: Vec<Option<u32>>,
}

/// Why [`build_overlay_root_seglist`] failed.
#[derive(Debug)]
enum OverlayRootError {
    /// Hunk 0 is too small to hold an `OverlayHeader` or lacks its magic:
    /// the file isn't a well-formed overlay executable
    /// (`ERROR_FILE_NOT_OBJECT`).
    BadHeader,
    /// The guest heap couldn't satisfy an allocation (`ERROR_NO_FREE_STORE`).
    Heap,
}

impl From<GuestHeapError> for OverlayRootError {
    fn from(_: GuestHeapError) -> Self {
        OverlayRootError::Heap
    }
}

impl OverlayRootError {
    fn dos_error(&self) -> i32 {
        match self {
            OverlayRootError::BadHeader => ERROR_FILE_NOT_OBJECT,
            OverlayRootError::Heap => ERROR_NO_FREE_STORE,
        }
    }
}

/// A loaded overlay node, keyed (in [`DosState::overlay_nodes`]) by the
/// `BPTR` of its first segment -- what `LoadSeg(NULL, table, fh)` returned
/// and what a manager later hands to `UnLoadSeg` when a sibling displaces
/// it.
#[derive(Debug)]
pub(crate) struct OverlayNodeInfo {
    /// The root's `oh_Segments` `BPTR`, the key of its
    /// [`DosState::overlay_roots`] entry.
    table_bptr: u32,
    /// Global index of the node's first hunk (it has one hunk per segment
    /// of its seglist).
    first_hunk: usize,
}

/// Builds an overlay root's seglist: allocates and links the root's own
/// hunks exactly like [`build_seglist`] (reused directly), then also
/// allocates the global `oh_Segments` array and the `oh_OVTab` copy in
/// guest memory, and patches hunk 0's `OverlayHeader` fields (see the
/// module docs). `file_handle_bptr` is the already-open guest
/// `FileHandle` `BPTR` (see [`DosState::open`]) to record as
/// `oh_FileHandle`.
///
/// Returns the root [`SegList`] (exactly as [`build_seglist`] would) and
/// the [`OverlayRootState`] to register under the `oh_Segments` `BPTR`
/// (`bptr_from_addr(state.segments_array_addr)`).
fn build_overlay_root_seglist(
    file: &HunkFile,
    overlay: &loader::OverlayInfo,
    file_handle_bptr: u32,
    source: OverlaySource,
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
) -> Result<(SegList, OverlayRootState), OverlayRootError> {
    // Validate hunk 0's OverlayHeader before allocating or writing
    // anything: it is file content. A hunk 0 too small to hold the
    // fields below, or without the 0x0000ABCD magic, used to hit a
    // `debug_assert` (debug builds) or, in release, write the manager's
    // fields past the end of the hunk into the next heap block
    // (issue #360).
    let header_len = (overlay_header::GV_OFFSET + 4) as usize;
    let hunk0 = file.hunks.first().ok_or(OverlayRootError::BadHeader)?;
    let magic = hunk0
        .data
        .get(overlay_header::MAGIC_OFFSET as usize..overlay_header::MAGIC_OFFSET as usize + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    if hunk0.reserved_size < header_len || magic != Some(overlay_header::MAGIC_VALUE) {
        return Err(OverlayRootError::BadHeader);
    }
    // `total_hunks` is the header's `table_size`: unvalidated, and 4 bytes
    // per hunk must fit a u32 (a plain `as u32 * 4` wrapped to a tiny
    // allocation while the loop below still walked every hunk).
    let total_hunks = overlay.total_hunks;
    let Ok(segments_bytes) = u32::try_from(total_hunks as u64 * 4) else {
        return Err(OverlayRootError::Heap);
    };
    let seglist = build_seglist(file, heap, mem)?;

    let root_payload_addrs: Vec<u32> = seglist
        .alloc_addrs
        .iter()
        .map(|&a| a.wrapping_add(SEG_HEADER_SIZE))
        .collect();

    // oh_OVTab: a plain copy of the HUNK_OVERLAY payload in guest memory
    // (not a BPTR -- the manager indexes into it with byte offsets
    // directly, per the disassembly-confirmed convention).
    let ovtab_bytes = overlay.table.raw.len() as u32 * 4;
    let ovtab_addr = match heap.alloc(&mut *mem, ovtab_bytes.max(4)) {
        Ok(a) => a,
        Err(e) => {
            for &addr in &seglist.alloc_addrs {
                let _ = heap.free(addr);
            }
            return Err(e.into());
        }
    };
    for (i, &word) in overlay.table.raw.iter().enumerate() {
        mem.write_u32(ovtab_addr.wrapping_add(i as u32 * 4), word);
    }

    // oh_Segments: one BPTR slot per hunk in the whole tree, zeroed for
    // not-yet-loaded overlay-node hunks, filled in for the root's own.
    let segments_addr = match heap.alloc(&mut *mem, segments_bytes.max(4)) {
        Ok(a) => a,
        Err(e) => {
            let _ = heap.free(ovtab_addr);
            for &addr in &seglist.alloc_addrs {
                let _ = heap.free(addr);
            }
            return Err(e.into());
        }
    };
    let mut payload_addrs: Vec<Option<u32>> = vec![None; overlay.total_hunks];
    for (i, &alloc_addr) in seglist.alloc_addrs.iter().enumerate() {
        let seg_bptr = bptr_from_addr(alloc_addr.wrapping_add(NEXT_SEG_OFFSET));
        mem.write_u32(segments_addr.wrapping_add(i as u32 * 4), seg_bptr);
        payload_addrs[i] = Some(root_payload_addrs[i]);
    }
    for i in seglist.alloc_addrs.len()..overlay.total_hunks {
        mem.write_u32(segments_addr.wrapping_add(i as u32 * 4), 0);
    }

    // Patch hunk 0's OverlayHeader. hunk 0 is always the root's entry
    // hunk (seglist.entry is its payload address).
    let hunk0_payload = seglist.entry;
    mem.write_u32(
        hunk0_payload.wrapping_add(overlay_header::FILE_HANDLE_OFFSET),
        file_handle_bptr,
    );
    mem.write_u32(
        hunk0_payload.wrapping_add(overlay_header::OVTAB_OFFSET),
        ovtab_addr,
    );
    let segments_bptr = bptr_from_addr(segments_addr);
    mem.write_u32(
        hunk0_payload.wrapping_add(overlay_header::SEGMENTS_OFFSET),
        segments_bptr,
    );
    // oh_GV: the BCPL global vector. Unused by C/asm managers (this
    // runtime has no BCPL global-vector support at all); left 0.
    mem.write_u32(hunk0_payload.wrapping_add(overlay_header::GV_OFFSET), 0);

    let state = OverlayRootState {
        source,
        segments_array_addr: segments_addr,
        ovtab_addr,
        file_handle_bptr,
        root_hunks: seglist.alloc_addrs.len(),
        payload_addrs,
    };
    Ok((seglist, state))
}

/// Whether an error from reading a command means "not there" -- nothing by
/// that name, or a directory -- as opposed to a real failure.
fn is_missing(code: i32) -> bool {
    code == ERROR_OBJECT_NOT_FOUND || code == crate::dosfile::ERROR_OBJECT_WRONG_TYPE
}

/// The program a `System()`/`Execute()` runs: a file on the host, or one read
/// off a volume held in a disk image, which has no host path (issue #461).
#[derive(Debug, Clone)]
pub enum ProgramSource {
    Host(PathBuf),
    Device {
        /// Its Amiga path (`DH0:C/Dir`), which PROGDIR: is the directory of.
        name: String,
        /// The whole file.
        bytes: Vec<u8>,
    },
}

impl ProgramSource {
    /// The executable's bytes.
    pub fn read(&self) -> std::io::Result<Vec<u8>> {
        match self {
            ProgramSource::Host(path) => std::fs::read(path),
            ProgramSource::Device { bytes, .. } => Ok(bytes.clone()),
        }
    }

    /// Where it is, for messages.
    pub fn display(&self) -> String {
        match self {
            ProgramSource::Host(path) => path.display().to_string(),
            ProgramSource::Device { name, .. } => name.clone(),
        }
    }

    /// Its own file name: the program's name as it knows itself.
    pub fn file_name(&self) -> String {
        match self {
            ProgramSource::Host(path) => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned()),
            ProgramSource::Device { name, .. } => {
                name.rsplit([':', '/']).next().unwrap_or(name).to_string()
            }
        }
    }

    /// The directory a program on a device volume is in, as an Amiga path
    /// (`DH0:C/`); `None` for a host program.
    pub fn device_dir(&self) -> Option<String> {
        match self {
            ProgramSource::Host(_) => None,
            ProgramSource::Device { name, .. } => {
                let end = name.rfind([':', '/'])? + 1;
                Some(name[..end].to_string())
            }
        }
    }
}

/// A resolved `System()`/`Execute()` request, handed to the host-side
/// [`DosState::system_runner`] callback -- see the module docs'
/// "`System()`/`Execute()` architecture" section.
#[derive(Debug, Clone)]
pub struct SystemRequest {
    /// The command line exactly as the guest passed it to `D1` (untouched
    /// -- e.g. useful for a runner that wants to log it).
    pub command_line: String,
    /// The command name that starts `command_line` (see
    /// [`split_command_line`]), resolved
    /// through the calling process's [`crate::vfs::Vfs`] to a real host
    /// path, or read off a volume held in a disk image (issue #461) --
    /// this is what the runner should actually execute.
    pub program: ProgramSource,
    /// The command's own command line, for
    /// [`crate::dispatch::StartConfig::raw_command_line`]: what follows the
    /// name in `command_line`, unchanged, and ended as
    /// [`crate::dispatch::command_line`] ends one.
    pub args: Vec<u8>,
    /// The calling process's local (`LV_VAR`) variables, keyed the way
    /// [`DosState::local_vars`] keys them, for the runner to give the
    /// nested program's process (see
    /// [`crate::dispatch::Runtime::set_local_var`]). Real `System()`
    /// starts the command in a new shell process through
    /// `CreateNewProc()`, passing the caller's tags on; `NP_CopyVars` is
    /// not among the tags it filters out and defaults to TRUE ("Copy
    /// local shell variables if they exist", NDK 3.2 `dos.doc`
    /// `SystemTagList`/`CreateNewProc`), so the shell starts with a copy
    /// of the caller's variables. Empty when the caller passed
    /// `NP_CopyVars, FALSE`. A copy, not a share: nothing the nested
    /// program sets or deletes reaches the caller. Each `(name, value)`
    /// pair has the name as the caller spelled it, which libnix's
    /// case-sensitive `getenv()` needs.
    pub local_vars: Vec<(Vec<u8>, Vec<u8>)>,
    /// The calling process's current directory when it is on a volume held
    /// in a disk image (issue #461), as
    /// [`crate::dispatch::SharedMounts::cwd`] carries it: the command
    /// starts in its caller's directory, as on an Amiga. A host current
    /// directory needs nothing here; the runner builds the nested `Vfs`
    /// with it.
    pub device_cwd: Option<(usize, u32)>,
    /// The calling process's command path (`cli_CommandDir`) as Amiga
    /// paths, for the command's own CLI to start with, as a shell's command
    /// inherits its path.
    pub command_dirs: Vec<String>,
}

/// The host-side `System()`/`Execute()` runner callback's type -- what
/// [`DosState::system_runner`] holds (see the module docs' "`System()`/
/// `Execute()` architecture" section). A `type` alias so the field's
/// declaration stays readable (and clippy's `type_complexity` lint
/// satisfied) without changing the shape of the hook itself.
pub type SystemRunner = Box<dyn FnMut(&SystemRequest) -> i32>;

impl DosState {
    /// `LoadSeg(name)`: resolves `name` through `self.vfs` (must already
    /// exist, matching `Open(MODE_OLDFILE)`'s semantics -- see
    /// [`crate::dosfile`]'s own "No VFS configured" note, which applies
    /// here identically), reads it, parses it as a hunk executable, and
    /// builds a seglist for it via [`build_seglist`] -- or, if it's an
    /// overlay executable's root node, via [`build_overlay_root_seglist`]
    /// (see the module docs' "Overlay executables" section). Returns the
    /// seglist's `BPTR` on success, or an `IoErr()` code on failure:
    /// [`crate::dosfile::ERROR_OBJECT_NOT_FOUND`] (no `Vfs`, or the path
    /// doesn't resolve), a mapped host I/O error, or
    /// [`crate::dosfile::ERROR_FILE_NOT_OBJECT`] if the file exists but
    /// doesn't parse as a hunk executable.
    pub fn load_seg(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
    ) -> Result<u32, i32> {
        if let Some(read) = self.dev_read_file(name) {
            // A program on a volume held in a disk image (issue #461).
            let bytes = read?;
            let hunk_file = loader::parse(&bytes).map_err(|_| ERROR_FILE_NOT_OBJECT)?;
            if let Some(overlay) = &hunk_file.overlay {
                // The manager `Seek`s and reads a `FileHandle` for the
                // file, so open one (a device file handle) and keep the
                // bytes for the nodes it asks for.
                let file_handle_bptr = self.open(heap, mem, name, MODE_OLDFILE)?;
                let (seglist, state) = build_overlay_root_seglist(
                    &hunk_file,
                    overlay,
                    file_handle_bptr,
                    OverlaySource::Image(std::rc::Rc::new(bytes)),
                    heap,
                    mem,
                )
                .map_err(|e| {
                    // The root is not coming; don't leave its file open.
                    self.close(heap, addr_from_bptr(file_handle_bptr));
                    e.dos_error()
                })?;
                let segments_bptr = bptr_from_addr(state.segments_array_addr);
                self.overlay_roots.insert(segments_bptr, state);
                self.overlay_root_tables
                    .insert(seglist.first_bptr, segments_bptr);
                self.seglists
                    .insert(seglist.first_bptr, seglist.alloc_addrs);
                return Ok(seglist.first_bptr);
            }
            let seglist = build_seglist(&hunk_file, heap, mem).map_err(|_| ERROR_NO_FREE_STORE)?;
            self.note_image(name, hunk_file, &seglist);
            self.seglists
                .insert(seglist.first_bptr, seglist.alloc_addrs);
            return Ok(seglist.first_bptr);
        }
        let vfs = self.vfs.as_ref().ok_or(ERROR_OBJECT_NOT_FOUND)?;
        let host_path = vfs
            .resolve(name, ResolveMode::MustExist)
            .map_err(|e| map_vfs_error(&e))?;
        let bytes = std::fs::read(&host_path).map_err(|e| map_io_error(&e))?;
        let hunk_file = loader::parse(&bytes).map_err(|_| ERROR_FILE_NOT_OBJECT)?;

        if let Some(overlay) = &hunk_file.overlay {
            // Overlay root: needs a real, Seek/Read-able guest FileHandle
            // the manager's own Seek() calls will resolve through later
            // (not just the raw bytes we already have) -- see the module
            // docs.
            let file_handle_bptr = self.open(heap, mem, name, MODE_OLDFILE)?;
            let (seglist, state) = build_overlay_root_seglist(
                &hunk_file,
                overlay,
                file_handle_bptr,
                OverlaySource::Host(host_path),
                heap,
                mem,
            )
            .map_err(|e| {
                // The root is not coming; don't leave its file open.
                self.close(heap, addr_from_bptr(file_handle_bptr));
                e.dos_error()
            })?;
            let segments_bptr = bptr_from_addr(state.segments_array_addr);
            self.overlay_roots.insert(segments_bptr, state);
            self.overlay_root_tables
                .insert(seglist.first_bptr, segments_bptr);
            self.seglists
                .insert(seglist.first_bptr, seglist.alloc_addrs);
            return Ok(seglist.first_bptr);
        }

        let seglist = build_seglist(&hunk_file, heap, mem).map_err(|_| ERROR_NO_FREE_STORE)?;
        self.note_image(name, hunk_file, &seglist);
        self.seglists
            .insert(seglist.first_bptr, seglist.alloc_addrs);
        Ok(seglist.first_bptr)
    }

    /// Records a loaded image for [`Self::locate_image_pc`].
    fn note_image(&mut self, name: &str, mut file: HunkFile, seglist: &SegList) {
        // Only the layout and the debug blocks are wanted: not the code, data and
        // relocations, which would keep a copy of every command's binary.
        for hunk in &mut file.hunks {
            hunk.data = Vec::new();
            hunk.relocs = Vec::new();
        }
        let payload_addrs = seglist
            .alloc_addrs
            .iter()
            .map(|addr| addr.wrapping_add(SEG_HEADER_SIZE))
            .collect();
        if self.images.len() >= MAX_IMAGES {
            // The oldest one that is not live: a resident library outlives a
            // run of short commands.
            let evict = self
                .images
                .iter()
                .position(|image| !image.live)
                .unwrap_or(0);
            self.images.remove(evict);
        }
        self.images.push(LoadedImage {
            name: name.to_string(),
            file: std::rc::Rc::new(file),
            payload_addrs,
            seglist: seglist.first_bptr,
            live: true,
        });
    }

    /// Names a guest PC that is inside an image `LoadSeg` loaded (see
    /// [`LoadedImage`]), or `None` if it is in none: a live image first, else
    /// the newest unloaded one that covered it.
    pub fn locate_image_pc(&self, pc: u32) -> Option<ImageLocation> {
        let find = |live: bool| {
            self.images
                .iter()
                .rev()
                .filter(|image| image.live == live)
                .find_map(|image| {
                    image
                        .file
                        .hunks
                        .iter()
                        .zip(&image.payload_addrs)
                        .enumerate()
                        .find_map(|(index, (hunk, &addr))| {
                            let offset = pc.checked_sub(addr)?;
                            ((offset as usize) < hunk.reserved_size).then(|| ImageLocation {
                                image: image.name.clone(),
                                hunk: index,
                                offset,
                                location: hunk.locate(offset),
                            })
                        })
                })
        };
        find(true).or_else(|| find(false))
    }

    /// Loads `host_path` directly (no `Vfs` resolution) into a seglist,
    /// exactly like [`Self::load_seg`] but for the one caller that has a
    /// host path with no corresponding Amiga name to begin with:
    /// [`crate::dispatch::Runtime`]'s top-level-program launch (see
    /// [`crate::dosfile::DosState::open_host_file_direct`]'s doc, and
    /// the module docs' "Overlay executables" section for why an overlay
    /// root specifically needs a real guest `FileHandle` at all). Same
    /// error/return contract as [`Self::load_seg`].
    pub fn load_seg_from_host_path(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        host_path: &std::path::Path,
    ) -> Result<u32, i32> {
        let bytes = std::fs::read(host_path).map_err(|e| map_io_error(&e))?;
        let hunk_file = loader::parse(&bytes).map_err(|_| ERROR_FILE_NOT_OBJECT)?;

        if let Some(overlay) = &hunk_file.overlay {
            let file_handle_bptr = self.open_host_file_direct(heap, mem, host_path)?;
            let (seglist, state) = build_overlay_root_seglist(
                &hunk_file,
                overlay,
                file_handle_bptr,
                OverlaySource::Host(host_path.to_path_buf()),
                heap,
                mem,
            )
            .map_err(|e| {
                // The root is not coming; don't leave its file open.
                self.close(heap, addr_from_bptr(file_handle_bptr));
                e.dos_error()
            })?;
            let segments_bptr = bptr_from_addr(state.segments_array_addr);
            self.overlay_roots.insert(segments_bptr, state);
            self.overlay_root_tables
                .insert(seglist.first_bptr, segments_bptr);
            self.seglists
                .insert(seglist.first_bptr, seglist.alloc_addrs);
            return Ok(seglist.first_bptr);
        }

        let seglist = build_seglist(&hunk_file, heap, mem).map_err(|_| ERROR_NO_FREE_STORE)?;
        self.note_image(&host_path.to_string_lossy(), hunk_file, &seglist);
        self.seglists
            .insert(seglist.first_bptr, seglist.alloc_addrs);
        Ok(seglist.first_bptr)
    }

    /// `LoadSeg(NULL, table, fh)` -- the overlay-continuation form a
    /// resident overlay manager calls to load one more node once it's
    /// `Seek()`ed `fh` to the node's `HUNK_HEADER` file offset (see the
    /// module docs' "Overlay executables" section, and the AmigaDOS
    /// Manual's "Loading an Overlaid Node"). `table` is the `oh_Segments`
    /// `BPTR` (looked up in [`Self::overlay_roots`]); `fh` is the guest
    /// `FileHandle` `BPTR` [`Self::load_seg`] opened for this root.
    ///
    /// Allocates and links the node's own hunks (their `next_seg` chain
    /// starts fresh -- linking them after the segment table's existing
    /// entries at `ot_FirstSegment` is the *manager's* job, not
    /// `LoadSeg`'s, per the Manual), resolves their relocations (which
    /// may target already-resident ancestor hunks), and writes each new
    /// hunk's segment `BPTR` into the shared global `oh_Segments` array.
    /// Returns the first new segment's `BPTR`, or `0` with `IoErr()` set
    /// on failure ([`crate::dosfile::ERROR_OBJECT_NOT_FOUND`] for an
    /// unknown `table`/`fh`, a mapped host I/O error, or
    /// [`crate::dosfile::ERROR_FILE_NOT_OBJECT`] if the node doesn't
    /// parse, or its relocations target a hunk that isn't loaded).
    pub fn load_overlay_node(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        table_bptr: u32,
        fh_bptr: u32,
    ) -> Result<u32, i32> {
        let state = self
            .overlay_roots
            .get(&table_bptr)
            .ok_or(ERROR_OBJECT_NOT_FOUND)?;
        let source = state.source.clone();
        let root_hunks = state.root_hunks;

        let fh_addr = addr_from_bptr(fh_bptr);
        // A zero-delta OFFSET_CURRENT Seek reports (without moving) the
        // position the manager itself just Seek()ed fh to.
        let position = self.seek(fh_addr, 0, OFFSET_CURRENT)?;

        let host_bytes;
        let bytes: &[u8] = match &source {
            OverlaySource::Host(path) => {
                host_bytes = std::fs::read(path).map_err(|e| map_io_error(&e))?;
                &host_bytes
            }
            OverlaySource::Image(bytes) => bytes,
        };
        let node = loader::parse_overlay_node(bytes, position as usize)
            .map_err(|_| ERROR_FILE_NOT_OBJECT)?;
        // A node's hunks follow the root's: one numbered over a root hunk
        // would replace that hunk's segment and address under the program's
        // feet (a node loaded again over its own earlier load is fine).
        if node.first_hunk < root_hunks {
            return Err(ERROR_FILE_NOT_OBJECT);
        }

        // Pass 1: allocate every new hunk (mirroring build_seglist's own
        // passes, just targeting global segment-table slots instead of a
        // fresh 0-indexed array).
        let mut alloc_addrs: Vec<u32> = Vec::with_capacity(node.hunks.len());
        for hunk in &node.hunks {
            // Checked, not wrapping -- see build_seglist's matching
            // check for why an overflowing declared size must fail
            // cleanly here rather than under-allocating.
            let Some(total) = u64::from(SEG_HEADER_SIZE)
                .checked_add(hunk.reserved_size as u64)
                .and_then(|total| u32::try_from(total).ok())
            else {
                for &addr in &alloc_addrs {
                    let _ = heap.free(addr);
                }
                return Err(ERROR_NO_FREE_STORE);
            };
            match alloc_hunk(heap, &mut *mem, total, hunk.memory) {
                Ok(addr) => alloc_addrs.push(addr),
                Err(_) => {
                    for &addr in &alloc_addrs {
                        let _ = heap.free(addr);
                    }
                    return Err(ERROR_NO_FREE_STORE);
                }
            }
        }
        let payload_addrs: Vec<u32> = alloc_addrs
            .iter()
            .map(|&a| a.wrapping_add(SEG_HEADER_SIZE))
            .collect();

        // Pass 2: header + payload content, chained within this node only
        // (next_seg = 0 for the node's own last hunk -- linking into the
        // rest of the tree is the manager's job).
        for (i, hunk) in node.hunks.iter().enumerate() {
            let alloc_addr = alloc_addrs[i];
            let payload_addr = payload_addrs[i];
            let seg_length = heap
                .size_of_live_alloc(alloc_addr)
                .unwrap_or(SEG_HEADER_SIZE.wrapping_add(hunk.reserved_size as u32));
            mem.write_u32(alloc_addr, seg_length);
            let next_bptr = alloc_addrs
                .get(i + 1)
                .map(|&next_addr| bptr_from_addr(next_addr.wrapping_add(NEXT_SEG_OFFSET)))
                .unwrap_or(0);
            mem.write_u32(alloc_addr.wrapping_add(NEXT_SEG_OFFSET), next_bptr);

            match hunk.kind {
                loader::HunkKind::Code | loader::HunkKind::Data => {
                    for (off, &byte) in hunk.data.iter().enumerate() {
                        mem.write_u8(payload_addr.wrapping_add(off as u32), byte);
                    }
                    for off in hunk.data.len()..hunk.reserved_size {
                        mem.write_u8(payload_addr.wrapping_add(off as u32), 0);
                    }
                }
                loader::HunkKind::Bss => {
                    for off in 0..hunk.reserved_size {
                        mem.write_u8(payload_addr.wrapping_add(off as u32), 0);
                    }
                }
            }
        }

        // Register the new hunks' payload addresses *before* resolving
        // relocations, so a node whose hunks reference each other (as
        // well as ancestors) resolves correctly.
        let state = self
            .overlay_roots
            .get_mut(&table_bptr)
            .ok_or(ERROR_OBJECT_NOT_FOUND)?;
        let saved: Vec<Option<u32>> = (0..payload_addrs.len())
            .map(|i| {
                state
                    .payload_addrs
                    .get(node.first_hunk + i)
                    .copied()
                    .flatten()
            })
            .collect();
        for (i, &payload_addr) in payload_addrs.iter().enumerate() {
            let global_index = node.first_hunk + i;
            if global_index >= state.payload_addrs.len() {
                for &addr in &alloc_addrs {
                    let _ = heap.free(addr);
                }
                restore_node_payloads(&mut state.payload_addrs, node.first_hunk, &saved);
                return Err(ERROR_FILE_NOT_OBJECT);
            }
            state.payload_addrs[global_index] = Some(payload_addr);
        }

        // Pass 3: relocations, which may target already-resident
        // ancestor hunks outside this node's own range.
        for (i, hunk) in node.hunks.iter().enumerate() {
            for reloc in &hunk.relocs {
                let Some(Some(target_addr)) = state.payload_addrs.get(reloc.target_hunk).copied()
                else {
                    for &addr in &alloc_addrs {
                        let _ = heap.free(addr);
                    }
                    restore_node_payloads(&mut state.payload_addrs, node.first_hunk, &saved);
                    return Err(ERROR_FILE_NOT_OBJECT);
                };
                let loc = payload_addrs[i].wrapping_add(reloc.offset);
                let existing = mem.read_u32(loc);
                mem.write_u32(
                    loc,
                    existing.wrapping_add(reloc_addend(reloc.kind, target_addr, loc)),
                );
            }
        }

        // Write each new hunk's own segment BPTR into the shared global
        // oh_Segments array.
        let segments_array_addr = state.segments_array_addr;
        for (i, &alloc_addr) in alloc_addrs.iter().enumerate() {
            let global_index = node.first_hunk + i;
            let seg_bptr = bptr_from_addr(alloc_addr.wrapping_add(NEXT_SEG_OFFSET));
            mem.write_u32(
                segments_array_addr.wrapping_add(global_index as u32 * 4),
                seg_bptr,
            );
        }

        // Track the node so the manager can `UnLoadSeg` it when a sibling
        // displaces it (it used to abort the run: "isn't a live seglist").
        let first_bptr = bptr_from_addr(alloc_addrs[0].wrapping_add(NEXT_SEG_OFFSET));
        self.overlay_nodes.insert(
            first_bptr,
            OverlayNodeInfo {
                table_bptr,
                first_hunk: node.first_hunk,
            },
        );
        self.seglists.insert(first_bptr, alloc_addrs);
        Ok(first_bptr)
    }

    /// `UnLoadSeg(seglist)`: frees every segment of a seglist previously
    /// returned by [`Self::load_seg`]. `bptr == 0` is a documented no-op
    /// (`Ok(())`). An unknown `bptr` is `Err` with a diagnostic message --
    /// see the module docs' "loud failure on an unknown seglist" section
    /// for why this is a bug-catching abort rather than a silent no-op.
    ///
    /// Everything is freed best-effort: a block that won't free is
    /// reported (the first such error is returned) but doesn't stop the
    /// rest, so an overlay root's table blocks and file handle are still
    /// released.
    pub fn unload_seg(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        bptr: u32,
    ) -> Result<(), String> {
        if bptr == 0 {
            return Ok(());
        }
        // Kept, as not live, so a report at exit can still name its PCs.
        for image in self.images.iter_mut().filter(|i| i.seglist == bptr) {
            image.live = false;
        }
        let Some(addrs) = self.seglists.remove(&bptr) else {
            return Err(format!(
                "UnLoadSeg: {bptr:#010x} isn't a live seglist (already unloaded, or never \
                 returned by LoadSeg)"
            ));
        };
        let mut first_err: Option<String> = None;
        let mut free = |heap: &mut GuestHeap, addr: u32, what: &str| {
            if let Err(e) = heap.free(addr) {
                first_err.get_or_insert_with(|| {
                    format!("UnLoadSeg: freeing {what} at {addr:#010x} (seglist {bptr:#010x}): {e}")
                });
            }
        };

        // An overlay node being displaced: its hunks stop being valid
        // relocation targets for nodes loaded later, and their slots in
        // the guest-visible `oh_Segments` array stop naming them (only
        // while a slot still holds this node's own BPTR -- the manager
        // may already have rewritten it).
        if let Some(node) = self.overlay_nodes.remove(&bptr)
            && let Some(state) = self.overlay_roots.get_mut(&node.table_bptr)
        {
            for (i, &alloc) in addrs.iter().enumerate() {
                let global = node.first_hunk + i;
                if let Some(slot) = state.payload_addrs.get_mut(global) {
                    *slot = None;
                }
                let slot_addr = state.segments_array_addr.wrapping_add(global as u32 * 4);
                if mem.read_u32(slot_addr) == bptr_from_addr(alloc.wrapping_add(NEXT_SEG_OFFSET)) {
                    mem.write_u32(slot_addr, 0);
                }
            }
        }
        // An overlay root: real UnLoadSeg recognises the 0xABCD magic and
        // also frees every node still loaded, the `oh_Segments` array and
        // the `oh_OVTab` copy, and closes `oh_FileHandle` (AmigaDOS Manual
        // 1.4.8).
        if let Some(table_bptr) = self.overlay_root_tables.remove(&bptr) {
            let loaded: Vec<u32> = self
                .overlay_nodes
                .iter()
                .filter(|(_, n)| n.table_bptr == table_bptr)
                .map(|(&first, _)| first)
                .collect();
            for first in loaded {
                self.overlay_nodes.remove(&first);
                for addr in self.seglists.remove(&first).unwrap_or_default() {
                    free(heap, addr, "an overlay node segment");
                }
            }
            if let Some(state) = self.overlay_roots.remove(&table_bptr) {
                free(heap, state.segments_array_addr, "the oh_Segments array");
                free(heap, state.ovtab_addr, "the oh_OVTab copy");
                self.close(heap, addr_from_bptr(state.file_handle_bptr));
            }
        }
        for addr in addrs {
            free(heap, addr, "a segment");
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Finds the program a command line names, the way the shell does: a
    /// bare name is looked up in the current directory first, then in
    /// the directories of the command path (`cli_CommandDir`, what the
    /// `Path` command edits and `PATH=` in a config file starts), then in
    /// C:. SAS/C, for one, runs its linker as
    /// "slink WITH ...".
    fn resolve_command(&mut self, program: &str) -> Result<ProgramSource, i32> {
        // A name with a volume in it is where it says.
        if program.contains(':') {
            if let Some(found) = self.read_device_command(program) {
                return found;
            }
            let vfs = self.vfs.as_ref().ok_or(ERROR_OBJECT_NOT_FOUND)?;
            return vfs
                .resolve(program, ResolveMode::MustExist)
                .map(ProgramSource::Host)
                .map_err(|e| map_vfs_error(&e));
        }
        // A bare name, as a shell looks for one: the current directory, then
        // the directories of the command path, then C:.
        //
        // The current directory: on a volume held in a disk image (issue
        // #461), or the host's. A directory by that name is not a command.
        let mut host_error = None;
        match self.read_device_command(program) {
            Some(Ok(source)) => return Ok(source),
            Some(Err(code)) if !is_missing(code) => return Err(code),
            Some(Err(_)) => {}
            None => {
                if let Some(vfs) = self.vfs.as_ref() {
                    match vfs.resolve(program, ResolveMode::MustExist) {
                        Ok(path) if path.is_file() => return Ok(ProgramSource::Host(path)),
                        Ok(_) => {}
                        Err(crate::vfs::VfsError::DeviceVolume { .. }) => {}
                        Err(e) => host_error = Some(map_vfs_error(&e)),
                    }
                }
            }
        }
        // An entry that can't be read is skipped, as a shell does. A name
        // with a `/` in it is a path from the current directory, not a
        // command to look for in the directories.
        if !program.contains('/') {
            for dir in self.command_dirs.clone() {
                if let Ok(Some(source)) = self.find_in_dir(&dir, program) {
                    return Ok(source);
                }
            }
        }
        // C: -- a multi-assign with a directory on a volume held in a disk
        // image among its others has each tried in turn, as the host's are.
        if self.vfs.as_ref().and_then(|v| v.assign_target_count("C")) > Some(1)
            && let Some(targets) = self.vfs.as_ref().and_then(|v| v.assign_target_list("C"))
            && targets.iter().any(|t| self.names_device_volume(t))
        {
            for target in targets {
                if let Some(source) = self.find_in_dir(&target, program)? {
                    return Ok(source);
                }
            }
            return Err(host_error.unwrap_or(ERROR_OBJECT_NOT_FOUND));
        }
        // C: may itself be an assign onto such a volume.
        if let Some(found) = self.read_device_command(&format!("C:{program}")) {
            match found {
                Ok(source) => return Ok(source),
                Err(code) if is_missing(code) => {}
                Err(code) => return Err(code),
            }
        }
        if let Some(vfs) = self.vfs.as_ref()
            && let Ok(path) = vfs.resolve(&format!("C:{program}"), ResolveMode::MustExist)
        {
            return Ok(ProgramSource::Host(path));
        }
        Err(host_error.unwrap_or(ERROR_OBJECT_NOT_FOUND))
    }

    /// `program` in the directory `dir` (an Amiga path), on a volume held in
    /// a disk image or on the host: the command found, or `None` if it isn't
    /// there (a missing file, or a directory by that name); `Err` for a real
    /// failure reading it.
    fn find_in_dir(&mut self, dir: &str, program: &str) -> Result<Option<ProgramSource>, i32> {
        let path = if dir.ends_with([':', '/']) {
            format!("{dir}{program}")
        } else {
            format!("{dir}/{program}")
        };
        // A directory on such a volume has to name it: a relative one is the
        // host's, not the device current directory's.
        if dir.contains(':')
            && self.names_device_volume(dir)
            && let Some(found) = self.read_device_command(&path)
        {
            return match found {
                Ok(source) => Ok(Some(source)),
                Err(code) if is_missing(code) => Ok(None),
                Err(code) => Err(code),
            };
        }
        Ok(self.vfs.as_ref().and_then(|vfs| {
            vfs.resolve(&path, ResolveMode::MustExist)
                .ok()
                .filter(|host| host.is_file())
                .map(ProgramSource::Host)
        }))
    }

    /// Reads the command path (`cli_CommandDir`) of the process `task` into
    /// [`DosState::command_dirs`], so a `Path ADD` or `Path RESET` the guest
    /// has done is what the next command is looked for in. A task without a
    /// CLI has no command path.
    pub(crate) fn refresh_command_dirs(&mut self, mem: &dyn AddressSpace, task: u32) {
        self.command_dirs.clear();
        if mem.read_u8(task + 8) != crate::exectask::NT_PROCESS {
            return;
        }
        let cli = mem.read_u32(task + crate::exectask::PR_CLI_OFFSET);
        if cli == 0 {
            return;
        }
        let mut node = mem.read_u32(addr_from_bptr(cli) + crate::exectask::CLI_COMMAND_DIR_OFFSET);
        let mut dirs = Vec::new();
        // The list is the guest's: stop at a loop.
        for _ in 0..1024 {
            if node == 0 {
                break;
            }
            let at = addr_from_bptr(node);
            let lock = mem.read_u32(at + 4);
            if lock != 0
                && let Ok(name) = self.name_from_lock(addr_from_bptr(lock))
            {
                dirs.push(name);
            }
            node = mem.read_u32(at);
        }
        self.command_dirs = dirs;
    }

    /// Gives the process `task` the command path `dirs` as its
    /// `cli_CommandDir`: a lock on each directory, in a node of the chain
    /// the `Path` command reads and edits. Returns the directories that
    /// could not be locked, which are left out.
    pub(crate) fn seed_command_dirs(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        task: u32,
        dirs: &[String],
    ) -> Vec<String> {
        self.command_dirs.clear();
        if mem.read_u8(task + 8) != crate::exectask::NT_PROCESS {
            return dirs.to_vec();
        }
        let cli = mem.read_u32(task + crate::exectask::PR_CLI_OFFSET);
        if cli == 0 {
            return dirs.to_vec();
        }
        let mut failed = Vec::new();
        // Built from the last directory back, each node pointing at the one
        // after it.
        let mut next = 0;
        for dir in dirs.iter().rev() {
            let Ok(lock) = self.lock(heap, mem, dir, crate::doslock::SHARED_LOCK) else {
                failed.push(dir.clone());
                continue;
            };
            let Ok(node) = heap.alloc(mem, 8) else {
                self.unlock(heap, addr_from_bptr(lock));
                failed.push(dir.clone());
                continue;
            };
            mem.write_u32(node, next);
            mem.write_u32(node + 4, lock);
            next = bptr_from_addr(node);
        }
        failed.reverse();
        mem.write_u32(
            addr_from_bptr(cli) + crate::exectask::CLI_COMMAND_DIR_OFFSET,
            next,
        );
        // As the guest now has them: by the names the locks give, which a
        // relative directory takes from where it was when it was locked.
        self.refresh_command_dirs(mem, task);
        failed
    }

    /// `name` read as a program off a volume held in a disk image, named by
    /// the path it has on that volume; `None` if `name` is not on one.
    fn read_device_command(&mut self, name: &str) -> Option<Result<ProgramSource, i32>> {
        let read = self.dev_read_file(name)?;
        Some(read.map(|bytes| {
            ProgramSource::Device {
                name: self
                    .dev_canonical_name(name)
                    .unwrap_or_else(|| name.to_string()),
                bytes,
            }
        }))
    }

    /// Shared `System()`/`Execute()` resolution + invocation: splits
    /// `command_line` into the program and its arguments
    /// ([`split_command_line`]), resolves the
    /// program through `self.vfs`, and -- if a
    /// [`Self::system_runner`] is installed -- calls it, returning its
    /// exit code. `Err` carries the `IoErr()` code to report on any
    /// failure to get that far: [`split_command_line`]'s, or for no `Vfs`,
    /// an unresolved path or no runner installed, all folded into the same
    /// [`ERROR_OBJECT_NOT_FOUND`] "couldn't run it" bucket, per the
    /// module docs' scope-cut note on why this is a clean failure rather
    /// than a loud one. `copy_vars` is `NP_CopyVars`: whether the
    /// request carries the caller's local variables (see
    /// [`SystemRequest::local_vars`]), spelled as in `names`
    /// ([`DosState::local_var_names`]).
    fn resolve_and_run(
        &mut self,
        command_line: &[u8],
        copy_vars: bool,
        names: &HashMap<String, Vec<u8>>,
    ) -> Result<i32, i32> {
        let (program, args) = split_command_line(command_line)?;
        let program_source = self.resolve_command(&program)?;

        let device_cwd = self.dev_cwd();
        let runner = self.system_runner.as_mut().ok_or(ERROR_OBJECT_NOT_FOUND)?;
        let request = SystemRequest {
            command_line: guest_name(command_line),
            program: program_source,
            args,
            local_vars: if copy_vars {
                crate::dosvar::spelled_local_vars(&self.local_vars, names)
            } else {
                Vec::new()
            },
            device_cwd,
            command_dirs: self.command_dirs.clone(),
        };
        Ok(runner(&request))
    }

    /// `System()`/`SystemTagList()`: returns the invoked command's exit
    /// code, or `-1` with `IoErr()` set if it couldn't be run at all
    /// (see [`Self::resolve_and_run`]). `copy_vars` is the tag list's
    /// `NP_CopyVars` (default TRUE), `names` the caller's variable names
    /// ([`DosState::local_var_names`]).
    pub fn system(
        &mut self,
        command_line: impl AsRef<[u8]>,
        copy_vars: bool,
        names: &HashMap<String, Vec<u8>>,
    ) -> i32 {
        match self.resolve_and_run(command_line.as_ref(), copy_vars, names) {
            Ok(code) => code,
            Err(io_err) => {
                self.set_io_err(io_err);
                -1
            }
        }
    }

    /// `Execute()`: returns whether the command was successfully
    /// *invoked* (independent of its own exit code) -- `true` maps to
    /// `D0 = DOSTRUE`, `false` to `D0 = DOSFALSE` with `IoErr()` set, in
    /// [`execute_handler`]. `Execute()` takes no tags and the command
    /// always gets a copy of the caller's local variables. The autodoc
    /// doesn't say so; real Kickstart 3.1 (40.63) does it
    /// (`fixtures/gen_vartest.py`, under Copperline).
    pub fn execute(
        &mut self,
        command_line: impl AsRef<[u8]>,
        names: &HashMap<String, Vec<u8>>,
    ) -> bool {
        match self.resolve_and_run(command_line.as_ref(), true, names) {
            Ok(_code) => true,
            Err(io_err) => {
                self.set_io_err(io_err);
                false
            }
        }
    }
}

/// Splits a command line into the command name and the command's own command
/// line, as the Shell does (checked on AmigaOS): the name may be in double
/// quotes, with `ReadItem`'s escapes, and the command gets what follows it
/// unchanged, its quotes included, for its own `ReadArgs` or startup code to
/// parse. Fails with [`ERROR_OBJECT_NOT_FOUND`] if there is no name, and with
/// [`ERROR_INVALID_COMPONENT_NAME`] if its closing quote is missing, which the
/// Shell calls an "Error in command name".
fn split_command_line(line: &[u8]) -> Result<(String, Vec<u8>), i32> {
    let line = line.trim_ascii();
    let (name, end) = if line.starts_with(b"\"") {
        crate::dosargs::read_quoted_item(line).ok_or(ERROR_INVALID_COMPONENT_NAME)?
    } else {
        let end = line
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(line.len());
        (line[..end].to_vec(), end)
    };
    if name.is_empty() {
        return Err(ERROR_OBJECT_NOT_FOUND);
    }
    let rest = line[end..].trim_ascii_start();
    Ok((
        guest_name(&name),
        crate::dispatch::end_command_line(rest.to_vec()),
    ))
}

// --- LVO handlers ---

/// `LoadSeg` (`D1` = name `CString*`, or `0` for the overlay-continuation
/// form -- see [`DosState::load_overlay_node`] and the module docs --
/// with `D2` = `oh_Segments` `BPTR`, `D3` = `oh_FileHandle` `BPTR`). `D0`
/// = seglist `BPTR`, or `0` with `IoErr()` set.
fn loadseg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let result = if name_ptr == 0 {
        let table_bptr = ctx.cpu.data_register(DataRegister(2));
        let fh_bptr = ctx.cpu.data_register(DataRegister(3));
        ctx.dos
            .load_overlay_node(ctx.heap, ctx.mem, table_bptr, fh_bptr)
    } else {
        let name = crate::guestmem::guest_name(&read_c_string(ctx.mem, name_ptr));
        ctx.dos.load_seg(ctx.heap, ctx.mem, &name)
    };
    match result {
        Ok(bptr) => ctx.cpu.set_data_register(DataRegister(0), bptr),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `UnLoadSeg` (`D1` = seglist `BPTR`). `D0` = `DOSTRUE` on success (see
/// the module docs for why this is written despite real `UnLoadSeg` not
/// documenting a meaningful return value). An unknown, non-zero seglist
/// aborts the run via [`DispatchError::HandlerFailed`] -- see the module
/// docs.
fn unloadseg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    match ctx.dos.unload_seg(ctx.heap, ctx.mem, bptr) {
        Ok(()) => {
            ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
            Ok(())
        }
        Err(message) => Err(DispatchError::HandlerFailed {
            library: "dos.library".to_string(),
            lvo: -156,
            handler_name: "UnLoadSeg".to_string(),
            message,
        }),
    }
}

/// `SYS_Dummy`, per `<dos/dostags.h>`: `TAG_USER + 32`.
const SYS_DUMMY: u32 = 0x8000_0000 + 32;
/// `SYS_Input`: the command's standard input, a `BPTR`.
const SYS_INPUT: u32 = SYS_DUMMY + 1;
/// `SYS_Output`: its standard output.
const SYS_OUTPUT: u32 = SYS_DUMMY + 2;
/// `SYS_Asynch`: don't wait for the command to finish.
const SYS_ASYNCH: u32 = SYS_DUMMY + 3;
/// `SYS_Error`: its error stream.
const SYS_ERROR: u32 = SYS_DUMMY + 6;

/// How a [`RunLine`]'s standard input or output is redirected.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Redirect {
    /// Not at all: the command gets its default.
    Default,
    /// `NIL:`.
    Nil,
    /// A file: read for `<file`, written for `>file`, added to for `>>file`.
    File { name: String, append: bool },
}

/// A command line of the Shell's built-in `Run`: the redirections it was
/// given, which the Shell takes off, and what is left, the command to start.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunLine {
    input: Redirect,
    output: Redirect,
    command: Vec<u8>,
}

/// What the Shell sees on a command line: a word, or the start of a
/// redirection, whose name is the word after it.
enum RunToken<'a> {
    Word(&'a [u8]),
    Output { append: bool },
    Input,
}

/// Splits `line` as the Shell does: words are separated by spaces and tabs
/// outside double quotes (inside them `*` escapes the next character, so
/// `*"` is a quote that does not end the string), and `>`, `>>` and `<` start
/// a redirection wherever they are outside quotes, `prog>file` included.
fn run_tokens(line: &[u8]) -> Vec<RunToken<'_>> {
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < line.len() {
        match line[i] {
            b' ' | b'\t' => i += 1,
            b'>' if line.get(i + 1) == Some(&b'>') => {
                tokens.push(RunToken::Output { append: true });
                i += 2;
            }
            b'>' => {
                tokens.push(RunToken::Output { append: false });
                i += 1;
            }
            b'<' => {
                tokens.push(RunToken::Input);
                i += 1;
            }
            _ => {
                let start = i;
                let mut quoted = false;
                while i < line.len() {
                    let byte = line[i];
                    if quoted && byte == b'*' {
                        i += 2; // the escaped character, which may be a quote
                        continue;
                    }
                    if byte == b'"' {
                        quoted = !quoted;
                    } else if !quoted && matches!(byte, b' ' | b'\t' | b'>' | b'<') {
                        break;
                    }
                    i += 1;
                }
                tokens.push(RunToken::Word(&line[start..i.min(line.len())]));
            }
        }
    }
    tokens
}

/// Reads `line` as a `Run` command line, if it is one: `Run`, in any case,
/// then redirections and the command, in any order, as `Run >NIL: <NIL:
/// OPELIM:Master` is (see [`run_tokens`] for what a redirection is). `None`
/// if the first word is not `Run`, or there is no command after it, or a
/// redirection has no name.
fn parse_run_line(line: &[u8]) -> Option<RunLine> {
    let mut tokens = run_tokens(line).into_iter();
    match tokens.next()? {
        RunToken::Word(word) if word.eq_ignore_ascii_case(b"run") => {}
        _ => return None,
    }
    let name_of = |token: Option<RunToken<'_>>| -> Option<String> {
        match token? {
            RunToken::Word(bytes) => Some(guest_name(bytes).trim_matches('"').to_string()),
            _ => None,
        }
    };
    let redirect = |name: String, append: bool| {
        if name.eq_ignore_ascii_case("NIL:") {
            Redirect::Nil
        } else {
            Redirect::File { name, append }
        }
    };
    let (mut input, mut output) = (Redirect::Default, Redirect::Default);
    let mut command: Vec<&[u8]> = Vec::new();
    while let Some(token) = tokens.next() {
        match token {
            RunToken::Output { append } => output = redirect(name_of(tokens.next())?, append),
            RunToken::Input => input = redirect(name_of(tokens.next())?, false),
            RunToken::Word(word) => command.push(word),
        }
    }
    if command.is_empty() {
        return None;
    }
    Some(RunLine {
        input,
        output,
        command: command.join(&b' '),
    })
}

/// A command line with its redirections taken off, as the Shell does for any
/// command (`SystemTagList`'s autodoc: "Normal Shell command-line parsing will
/// be done including redirection on 'command'").
#[derive(Debug, Clone, PartialEq, Eq)]
struct Redirected {
    input: Redirect,
    output: Redirect,
    /// The line without them: everything else as it was, spacing and quotes
    /// included, since the command parses its own arguments.
    command: Vec<u8>,
}

/// Takes `>file`, `>>file` and `<file` off `line` (see [`run_tokens`] for what
/// a redirection is: outside double quotes, `prog>file` included, a space
/// allowed after the operator). `Ok(None)` if there is none, `Err` with
/// `IoErr` [`crate::dosargs::ERROR_REQUIRED_ARG_MISSING`] if an operator has
/// no name after it. `NIL:` is [`Redirect::Nil`]. Where a redirection of the
/// same stream is given twice the last one counts.
fn strip_redirections(line: &[u8]) -> Result<Option<Redirected>, i32> {
    let mut kept = Vec::with_capacity(line.len());
    let (mut input, mut output) = (Redirect::Default, Redirect::Default);
    let mut found = false;
    let mut i = 0;
    // Where a word that starts at `at` ends: the first space, tab, `>` or `<`
    // outside quotes (inside them `*` escapes the next character).
    let word_end = |at: usize| {
        let mut i = at;
        let mut quoted = false;
        while i < line.len() {
            let byte = line[i];
            if quoted && byte == b'*' {
                i += 2;
                continue;
            }
            if byte == b'"' {
                quoted = !quoted;
            } else if !quoted && matches!(byte, b' ' | b'\t' | b'>' | b'<') {
                break;
            }
            i += 1;
        }
        i.min(line.len())
    };
    while i < line.len() {
        match line[i] {
            op @ (b'>' | b'<') => {
                found = true;
                let append = op == b'>' && line.get(i + 1) == Some(&b'>');
                i += if append { 2 } else { 1 };
                while matches!(line.get(i), Some(b' ' | b'\t')) {
                    i += 1;
                }
                let end = word_end(i);
                if end == i {
                    return Err(crate::dosargs::ERROR_REQUIRED_ARG_MISSING);
                }
                // A quoted name is read as `ReadItem` reads one (its `*`
                // escapes undone), as the command's own name is.
                let word = &line[i..end];
                let name = match crate::dosargs::read_quoted_item(word) {
                    Some((bytes, used)) if word.starts_with(b"\"") && used == word.len() => {
                        guest_name(&bytes)
                    }
                    _ => guest_name(word).trim_matches('"').to_string(),
                };
                i = end;
                let redirect = if name.eq_ignore_ascii_case("NIL:") {
                    Redirect::Nil
                } else {
                    Redirect::File { name, append }
                };
                if op == b'>' {
                    output = redirect;
                } else {
                    input = redirect;
                }
            }
            b' ' | b'\t' => {
                kept.push(line[i]);
                i += 1;
            }
            _ => {
                let end = word_end(i).max(i + 1);
                kept.extend_from_slice(&line[i..end]);
                i = end;
            }
        }
    }
    Ok(found.then(|| Redirected {
        input,
        output,
        command: kept.trim_ascii().to_vec(),
    }))
}

/// What a `Run` command line failed at.
enum RunError {
    /// A redirection could not be opened: the Shell's command fails, with this
    /// `IoErr()`.
    Redirect(i32),
    /// The command could not be started. `Run` itself succeeded, and the
    /// failure is the new process's to report (see [`run_builtin`]).
    Start(i32),
}

/// The `Run` command, as the Shell has it built in: starts `run.command` as a
/// process of its own in this runtime and returns at once, so that a program
/// that keeps a server of its own going (`Run >NIL: <NIL: OPELIM:Master`)
/// does. A real Kickstart 3.1 and 3.2 have `Run` in ROM, so this is what
/// `System("Run ...")` does with no `C:Run` at all (Copperline, a boot with
/// only a file system of a few files: `Run >NIL: <NIL: TEST:child` started
/// `TEST:child`, and `System` returned 0).
///
/// Measured there with a child that reports its `Input()` and `Output()`: the
/// command's input is `NIL:` unless `<file` says otherwise, and its output the
/// console unless `>file` or `>NIL:` does. Its arguments are the line's, with
/// the redirections taken off (`Run TEST:child hello world` gave it two). Case
/// does not matter. `System` returns 0 when `Run` has done its part, also when
/// the command was not found, which the new process then reports; here that is
/// a note on stderr, since there is no console of its own for it.
///
/// Not done: `Run` writes `[CLI 3]`, the new process's CLI number, to its own
/// output when that isn't `NIL:` (seen in the caller's output file); this
/// runtime numbers no CLIs (`MaxCli` is 0).
fn run_builtin<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    run: &RunLine,
    copy_vars: bool,
    caller_output: Option<u32>,
) -> Result<(), RunError> {
    use crate::dosfile::{MODE_NEWFILE, MODE_READWRITE, OFFSET_END};
    let mut opened: Vec<u32> = Vec::new();
    let mut close = 0;
    let result = (|| {
        let mut open = |ctx: &mut HandlerContext<'_, C>, name: &str, mode| {
            let bptr = ctx
                .dos
                .open(ctx.heap, ctx.mem, name, mode)
                .map_err(RunError::Redirect)?;
            opened.push(bptr);
            Ok::<u32, RunError>(bptr)
        };
        let input = match &run.input {
            Redirect::Default | Redirect::Nil => open(ctx, "NIL:", MODE_OLDFILE)?,
            Redirect::File { name, .. } => open(ctx, name, MODE_OLDFILE)?,
        };
        close |= crate::exectask::PRF_CLOSEINPUT;
        let output = match &run.output {
            // `Run`'s own output, which is the `SYS_Output` or `Execute` output
            // it was given (the caller's, which it closes) and otherwise the
            // console.
            Redirect::Default => match caller_output {
                Some(bptr) => bptr,
                None => {
                    let addr = ctx
                        .dos
                        .console_output_addr(ctx.heap, ctx.mem)
                        .map_err(RunError::Redirect)?;
                    bptr_from_addr(addr)
                }
            },
            Redirect::Nil => {
                close |= crate::exectask::PRF_CLOSEOUTPUT;
                open(ctx, "NIL:", MODE_OLDFILE)?
            }
            Redirect::File {
                name,
                append: false,
            } => {
                close |= crate::exectask::PRF_CLOSEOUTPUT;
                open(ctx, name, MODE_NEWFILE)?
            }
            Redirect::File { name, append: true } => {
                close |= crate::exectask::PRF_CLOSEOUTPUT;
                let bptr = open(ctx, name, MODE_READWRITE)?;
                ctx.dos
                    .seek(addr_from_bptr(bptr), 0, OFFSET_END)
                    .map_err(RunError::Redirect)?;
                bptr
            }
        };
        // Its error stream is its output, which is closed once.
        let streams = ChildStreams {
            input,
            output,
            error: output,
            close,
        };
        start_system_child(ctx, &run.command, 0, copy_vars, Some(streams))
            .map(|_| ())
            .map_err(RunError::Start)
    })();
    if result.is_err() {
        for bptr in opened {
            ctx.dos.close(ctx.heap, addr_from_bptr(bptr));
        }
    }
    result
}

/// What `SystemTagList` or `Execute` does for a `Run` command line: `0`
/// when `Run` did its part, and `-1` with `IoErr()` set if a redirection
/// could not be opened.
fn run_builtin_result<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    run: &RunLine,
    copy_vars: bool,
    caller_output: Option<u32>,
) -> i32 {
    match run_builtin(ctx, run, copy_vars, caller_output) {
        Ok(()) => 0,
        Err(RunError::Redirect(io_err)) => {
            ctx.dos.set_io_err(io_err);
            -1
        }
        Err(RunError::Start(io_err)) => {
            eprintln!(
                "volamos: Run: {}: could not be started (IoErr {io_err})",
                guest_name(&run.command)
            );
            0
        }
    }
}

/// The standard streams a command started in the background is given, as
/// `BPTR`s, and which of them its process closes when it ends.
struct ChildStreams {
    input: u32,
    output: u32,
    error: u32,
    close: u32,
}

/// `SystemTagList` (`D1` = command `CString*`, `D2` = `struct TagItem*`
/// tag list). `D0` = the command's exit code, or `-1` with `IoErr()`
/// set; for `SYS_Asynch`, `0` once it has started.
///
/// A command line that is `Run` and a command is the built-in `Run`
/// ([`run_builtin`]): the command starts in the background and `D0` is 0,
/// whatever tags it was given.
///
/// `SYS_Asynch` starts the command as a new process in this same
/// runtime, concurrent with the caller ([`start_system_child`]).
/// Everything else still takes the synchronous nested-runtime path the
/// module docs describe, with the tag list read but not acted on --
/// including a synchronous `SYS_Input`/`SYS_Output` -- except when one of
/// those is a handle a guest handler serves ([`crate::dosguest`], issue #611):
/// that command runs in this runtime like an asynchronous one, with those
/// streams (left open: DOS closes only an asynchronous command's), and the
/// caller is parked until it ends ([`crate::dosfile::SystemWait`]). Both paths honor
/// `NP_CopyVars`, which real `SystemTagList` passes on to
/// `CreateNewProc()`: the command gets a copy of the caller's local
/// variables unless it is FALSE.
fn system_tag_list_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let cmd_ptr = ctx.cpu.data_register(DataRegister(1));
    let tags = ctx.cpu.data_register(DataRegister(2));
    let command_line = read_c_string(ctx.mem, cmd_ptr);

    // Back from waiting for the command of an in-process synchronous run
    // (below): the call is entered again from the start once it has ended.
    if let Some(done) = ctx.dos.system_waits.get(&ctx.current_task).copied() {
        match done.code {
            Some(code) => {
                ctx.dos.system_waits.remove(&ctx.current_task);
                finish_wait(ctx, code, false);
            }
            None => wait_for_system_child(ctx, done.wait_id, false)?,
        }
        return Ok(());
    }

    let asynch =
        crate::exectask::tag_data(ctx.mem, tags, SYS_ASYNCH).is_some_and(|value| value != 0);
    let copy_vars = crate::exectask::tag_data(ctx.mem, tags, crate::exectask::NP_COPYVARS)
        .is_none_or(|value| value != 0);
    ctx.dos.refresh_command_dirs(ctx.mem, ctx.current_task);
    let run_line = parse_run_line(&command_line);
    // Any other command line may carry redirections, which the Shell takes off.
    let redirected = match &run_line {
        Some(_) => None,
        None => match strip_redirections(&command_line) {
            Ok(redirected) => redirected,
            Err(io_err) => {
                ctx.dos.set_io_err(io_err);
                ctx.cpu.set_data_register(DataRegister(0), (-1i32) as u32);
                return Ok(());
            }
        },
    };
    let code = if let Some(run) = run_line {
        // Its output, unless it redirects it: `SYS_Output`, as measured on
        // Kickstart 3.1 (`[CLI 3]` went to the file, and the command's
        // `Output()` was not the console), and the console without one.
        let output = crate::exectask::tag_data(ctx.mem, tags, SYS_OUTPUT).filter(|&bptr| bptr != 0);
        run_builtin_result(ctx, &run, copy_vars, output)
    } else if let Some(redirected) = redirected {
        match start_redirected(ctx, &redirected, tags, copy_vars, asynch) {
            Ok(_) if asynch => 0,
            Ok(child) => {
                // A synchronous command with files of its own runs here, as
                // a process, and the caller waits for it.
                wait_for_new_child(ctx, child, false)?;
                return Ok(());
            }
            Err(io_err) => {
                ctx.dos.set_io_err(io_err);
                -1
            }
        }
    } else if asynch {
        match start_system_child(ctx, &command_line, tags, copy_vars, None) {
            Ok(_) => 0,
            Err(io_err) => {
                ctx.dos.set_io_err(io_err);
                -1
            }
        }
    } else if let Some(streams) = guest_handler_streams(ctx, tags) {
        // A synchronous command whose standard streams belong to a handler
        // the program itself runs (`bebbosshd`'s command, issue #611) cannot
        // go to a nested run, which is another address space: it runs here as
        // a process of its own and the caller waits for it, as DOS does.
        match start_system_child(ctx, &command_line, tags, copy_vars, Some(streams)) {
            Ok(child) => {
                wait_for_new_child(ctx, child, false)?;
                return Ok(());
            }
            Err(io_err) => {
                ctx.dos.set_io_err(io_err);
                -1
            }
        }
    } else {
        let names = if copy_vars {
            ctx.dos.local_var_names(ctx.mem)
        } else {
            HashMap::new()
        };
        let code = ctx.dos.system(&command_line, copy_vars, &names);
        ctx.disks.notice_changes(ctx.mem, ctx.tasks);
        code
    };
    ctx.cpu.set_data_register(DataRegister(0), code as u32);
    Ok(())
}

/// The standard streams of a synchronous `SystemTagList` when `SYS_Input` or
/// `SYS_Output` is a handle a guest handler serves ([`crate::dosguest`]); a
/// stream not given is the caller's own. None if neither is. DOS does not
/// close what a synchronous command was given.
fn guest_handler_streams<C: Cpu>(ctx: &HandlerContext<'_, C>, tags: u32) -> Option<ChildStreams> {
    let tag = |id| crate::exectask::tag_data(ctx.mem, tags, id).filter(|&bptr| bptr != 0);
    let (input, output) = (tag(SYS_INPUT), tag(SYS_OUTPUT));
    let is_guest = |bptr: Option<u32>| {
        bptr.is_some_and(|bptr| {
            crate::dosguest::handler_port(ctx, crate::guestmem::addr_from_bptr(bptr)).is_some()
        })
    };
    if !is_guest(input) && !is_guest(output) {
        return None;
    }
    let task = ctx.current_task;
    let own = |offset| ctx.mem.read_u32(task + offset);
    let output = output.unwrap_or_else(|| own(crate::exectask::PR_COS_OFFSET));
    Some(ChildStreams {
        input: input.unwrap_or_else(|| own(crate::exectask::PR_CIS_OFFSET)),
        output,
        error: tag(SYS_ERROR).unwrap_or(output),
        close: 0,
    })
}

/// Starts `redirected`'s command as a process of this runtime with its
/// redirections open as its standard streams: `<file` its input, `>file`
/// (created or truncated) or `>>file` (added to) or `>NIL:` its output; a
/// stream not redirected is the call's `SYS_Input`/`SYS_Output`/`SYS_Error`, else
/// the caller's own. The process closes what was opened for it, and, for an
/// `asynch` command, what the tags gave it (a synchronous command's tag
/// streams stay the caller's). On failure nothing is left open.
fn start_redirected<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    redirected: &Redirected,
    tags: u32,
    copy_vars: bool,
    asynch: bool,
) -> Result<u32, i32> {
    use crate::dosfile::{MODE_NEWFILE, MODE_READWRITE, OFFSET_END};
    let mut opened: Vec<u32> = Vec::new();
    let mut close = 0;
    let streams = (|| {
        let mut open = |ctx: &mut HandlerContext<'_, C>, name: &str, mode| {
            let bptr = ctx.dos.open(ctx.heap, ctx.mem, name, mode)?;
            opened.push(bptr);
            Ok::<u32, i32>(bptr)
        };
        let tag = |ctx: &HandlerContext<'_, C>, id| {
            crate::exectask::tag_data(ctx.mem, tags, id).filter(|&bptr| bptr != 0)
        };
        let own = |ctx: &HandlerContext<'_, C>, offset| ctx.mem.read_u32(ctx.current_task + offset);
        let input = match &redirected.input {
            Redirect::Default => match tag(ctx, SYS_INPUT) {
                Some(bptr) => {
                    if asynch {
                        close |= crate::exectask::PRF_CLOSEINPUT;
                    }
                    bptr
                }
                None => own(ctx, crate::exectask::PR_CIS_OFFSET),
            },
            Redirect::Nil => {
                close |= crate::exectask::PRF_CLOSEINPUT;
                open(ctx, "NIL:", MODE_OLDFILE)?
            }
            Redirect::File { name, .. } => {
                close |= crate::exectask::PRF_CLOSEINPUT;
                open(ctx, name, MODE_OLDFILE)?
            }
        };
        let output = match &redirected.output {
            Redirect::Default => match tag(ctx, SYS_OUTPUT) {
                Some(bptr) => {
                    if asynch {
                        close |= crate::exectask::PRF_CLOSEOUTPUT;
                    }
                    bptr
                }
                None => own(ctx, crate::exectask::PR_COS_OFFSET),
            },
            Redirect::Nil => {
                close |= crate::exectask::PRF_CLOSEOUTPUT;
                open(ctx, "NIL:", MODE_OLDFILE)?
            }
            Redirect::File {
                name,
                append: false,
            } => {
                close |= crate::exectask::PRF_CLOSEOUTPUT;
                open(ctx, name, MODE_NEWFILE)?
            }
            Redirect::File { name, append: true } => {
                close |= crate::exectask::PRF_CLOSEOUTPUT;
                let bptr = open(ctx, name, MODE_READWRITE)?;
                ctx.dos.seek(addr_from_bptr(bptr), 0, OFFSET_END)?;
                bptr
            }
        };
        // A redirection of the output leaves the error stream alone.
        let error = match tag(ctx, SYS_ERROR) {
            Some(bptr) => {
                if asynch {
                    close |= crate::exectask::PRF_CLOSEERROR;
                }
                bptr
            }
            None => own(ctx, crate::exectask::PR_CES_OFFSET),
        };
        Ok::<ChildStreams, i32>(ChildStreams {
            input,
            output,
            error,
            close,
        })
    })();
    let started = streams.and_then(|streams| {
        start_system_child(ctx, &redirected.command, tags, copy_vars, Some(streams))
    });
    if started.is_err() {
        for bptr in opened {
            ctx.dos.close(ctx.heap, addr_from_bptr(bptr));
        }
    }
    started
}

/// Records that the caller of a synchronous in-process command waits for
/// `child`, and parks it ([`wait_for_system_child`]).
fn wait_for_new_child<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    child: u32,
    execute: bool,
) -> Result<(), DispatchError> {
    let wait_id = ctx.dos.next_pipe_id;
    ctx.dos.next_pipe_id += 1;
    ctx.dos.system_waits.insert(
        ctx.current_task,
        crate::dosfile::SystemWait {
            child,
            wait_id,
            code: None,
        },
    );
    wait_for_system_child(ctx, wait_id, execute)
}

/// Parks the caller of a synchronous in-process `SystemTagList` until its
/// command's process ends ([`crate::dosfile::SystemWait`]); the call is entered
/// again then.
fn wait_for_system_child<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    wait_id: u32,
    execute: bool,
) -> Result<(), DispatchError> {
    let call = if execute { "Execute" } else { "SystemTagList" };
    let lvo = crate::dospipe::dos_lvo(call);
    let reason = "would deadlock: its command is blocked for good, no other task is \
                  runnable and no pending timer could ever change that";
    loop {
        match crate::dospipe::park_on(ctx, wait_id, lvo, call, reason)? {
            crate::dospipe::Parked::Switched => return Ok(()),
            crate::dospipe::Parked::Retry => {
                // The timer that fired let the command end: collect it.
                if let Some(code) = ctx
                    .dos
                    .system_waits
                    .get(&ctx.current_task)
                    .and_then(|wait| wait.code)
                {
                    ctx.dos.system_waits.remove(&ctx.current_task);
                    finish_wait(ctx, code, execute);
                    return Ok(());
                }
            }
        }
    }
}

/// The result of a call that waited for its command: `SystemTagList`'s is the
/// command's return code, `Execute`'s only that it was run.
fn finish_wait<C: Cpu>(ctx: &mut HandlerContext<'_, C>, code: i32, execute: bool) {
    let result = if execute { DOSTRUE } else { code as u32 };
    ctx.cpu.set_data_register(DataRegister(0), result);
}

/// `SystemTagList(.., SYS_Asynch, TRUE, ..)`: loads the command's
/// program and starts it as a process of its own, in this runtime, so it
/// runs alongside the caller and can share its pipes (`popen()`'s
/// `PIPE:` channel) -- the nested-runtime route can't, being a separate
/// address space.
///
/// The process gets what a shell would give a command: a real CLI (with
/// the command name as typed, for `GetProgramName`/`argv[0]`), the
/// arguments as `A0`/`D0` with the trailing newline a shell's command
/// line has, and `SYS_Input`/`SYS_Output`/`SYS_Error` as its standard
/// handles -- which it closes when it ends, as for any asynchronous
/// command. A handle not given is the caller's own, left open. The
/// tag list also reaches `CreateNewProc`: `NP_ExitCode`/`NP_ExitData`
/// are honored, so the caller learns when the command ends and how
/// (`cli_ReturnCode`), and so is `NP_CopyVars`.
///
/// On failure nothing the caller passed in is closed: it still owns the
/// handles.
fn start_system_child<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    command_line: &[u8],
    tags: u32,
    copy_vars: bool,
    streams: Option<ChildStreams>,
) -> Result<u32, i32> {
    let (program, args) = split_command_line(command_line)?;
    let source = ctx.dos.resolve_command(&program)?;

    let seglist = match &source {
        ProgramSource::Host(host_path) => ctx
            .dos
            .load_seg_from_host_path(ctx.heap, ctx.mem, host_path)?,
        // On a volume held in a disk image (issue #461): by its Amiga path.
        ProgramSource::Device { name, .. } => ctx.dos.load_seg(ctx.heap, ctx.mem, name)?,
    };
    let entry = ctx.dos.seglists[&seglist][0].wrapping_add(SEG_HEADER_SIZE);

    let parent = ctx.current_task;
    let tag = |id| crate::exectask::tag_data(ctx.mem, tags, id);
    let (input, output, error) = match &streams {
        Some(streams) => (
            Some(streams.input),
            Some(streams.output),
            Some(streams.error),
        ),
        None => (tag(SYS_INPUT), tag(SYS_OUTPUT), tag(SYS_ERROR)),
    };
    let mut flags = streams.as_ref().map_or(0, |streams| streams.close);
    if streams.is_none() {
        if input.is_some() {
            flags |= crate::exectask::PRF_CLOSEINPUT;
        }
        if output.is_some() {
            flags |= crate::exectask::PRF_CLOSEOUTPUT;
        }
        if error.is_some_and(|bptr| bptr != 0) {
            flags |= crate::exectask::PRF_CLOSEERROR;
        }
    }
    let inherit = |ctx: &HandlerContext<'_, C>, offset| ctx.mem.read_u32(parent + offset);
    let spec = crate::exectask::SpawnSpec {
        entry,
        // Guest-writable task fields: an inverted pair must not panic the
        // host (debug) or wrap to a ~4 GiB stack request (release).
        stack_size: ctx
            .mem
            .read_u32(parent + TC_SPUPPER)
            .saturating_sub(ctx.mem.read_u32(parent + TC_SPLOWER))
            .max(MIN_STACK_SIZE),
        name: program.clone(),
        priority: ctx.mem.read_u8(parent + crate::execlist::LN_PRI) as i8,
        args: Some(args),
        input: Some(input.unwrap_or_else(|| inherit(ctx, crate::exectask::PR_CIS_OFFSET))),
        output: Some(output.unwrap_or_else(|| inherit(ctx, crate::exectask::PR_COS_OFFSET))),
        error: error.unwrap_or_else(|| inherit(ctx, crate::exectask::PR_CES_OFFSET)),
        flags,
        console: None,
        window: None,
        exit_code: tag(crate::exectask::NP_EXITCODE).unwrap_or(0),
        exit_data: tag(crate::exectask::NP_EXITDATA).unwrap_or(0),
        current_dir: None,
        home_dir: None,
        copy_vars,
        cli_command_name: Some(program),
        seglist,
    };
    let Some(child) = crate::exectask::spawn_process(ctx, spec) else {
        let _ = ctx.dos.unload_seg(ctx.heap, ctx.mem, seglist);
        return Err(ERROR_NO_FREE_STORE);
    };
    // The command's CLI starts with its caller's command path, as a shell's
    // command does. `seed_command_dirs` leaves the caller's own list as it
    // was in `command_dirs`.
    let dirs = ctx.dos.command_dirs.clone();
    ctx.dos.seed_command_dirs(ctx.heap, ctx.mem, child, &dirs);
    ctx.dos.command_dirs = dirs;
    Ok(child)
}

/// `Execute` (`D1` = command `CString*`, `D2` = input `BPTR`, `D3` =
/// output `BPTR` -- `D2`/`D3` read but never acted on; see the module
/// docs' scope cuts). `D0` = `DOSTRUE`/`DOSFALSE` (whether the command was
/// successfully invoked, *not* its exit code -- see the module docs).
fn execute_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    // Back from waiting for a redirected command (below): the call is entered
    // again once it has ended.
    if let Some(done) = ctx.dos.system_waits.get(&ctx.current_task).copied() {
        match done.code {
            Some(code) => {
                ctx.dos.system_waits.remove(&ctx.current_task);
                finish_wait(ctx, code, true);
            }
            None => wait_for_system_child(ctx, done.wait_id, true)?,
        }
        return Ok(());
    }
    let cmd_ptr = ctx.cpu.data_register(DataRegister(1));
    let _input_bptr = ctx.cpu.data_register(DataRegister(2)); // unused: see module docs
    let _output_bptr = ctx.cpu.data_register(DataRegister(3)); // only a Run line's output
    let command_line = read_c_string(ctx.mem, cmd_ptr);
    ctx.dos.refresh_command_dirs(ctx.mem, ctx.current_task);
    if let Some(run) = parse_run_line(&command_line) {
        let output = Some(_output_bptr).filter(|&bptr| bptr != 0);
        let ok = run_builtin_result(ctx, &run, true, output) == 0;
        ctx.cpu
            .set_data_register(DataRegister(0), if ok { DOSTRUE } else { DOSFALSE });
        return Ok(());
    }
    match strip_redirections(&command_line) {
        Ok(Some(redirected)) => {
            // A command with redirections runs here, as a process, and the
            // caller waits for it, as for `SystemTagList`.
            match start_redirected(ctx, &redirected, 0, true, false) {
                Ok(child) => return wait_for_new_child(ctx, child, true),
                Err(io_err) => {
                    ctx.dos.set_io_err(io_err);
                    ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
                    return Ok(());
                }
            }
        }
        Ok(None) => {}
        Err(io_err) => {
            ctx.dos.set_io_err(io_err);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
            return Ok(());
        }
    }
    let names = ctx.dos.local_var_names(ctx.mem);
    let ok = ctx.dos.execute(&command_line, &names);
    // A command that ejected a disk causes this runtime's change
    // interrupts as the call returns, not at its next request on the unit.
    ctx.disks.notice_changes(ctx.mem, ctx.tasks);
    ctx.cpu
        .set_data_register(DataRegister(0), if ok { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// `D2-D7` and `A2-A5`, the registers a library call keeps for its caller.
struct KeptRegisters {
    data: [u32; 6],
    address: [u32; 4],
}

impl KeptRegisters {
    fn save<C: Cpu>(cpu: &C) -> Self {
        Self {
            data: std::array::from_fn(|i| cpu.data_register(DataRegister(2 + i as u8))),
            address: std::array::from_fn(|i| cpu.address_register(AddressRegister(2 + i as u8))),
        }
    }

    fn restore<C: Cpu>(&self, cpu: &mut C) {
        for (i, &value) in self.data.iter().enumerate() {
            cpu.set_data_register(DataRegister(2 + i as u8), value);
        }
        for (i, &value) in self.address.iter().enumerate() {
            cpu.set_address_register(AddressRegister(2 + i as u8), value);
        }
    }
}

/// `RunCommand` (`D1` = seglist `BPTR` from a prior `LoadSeg`, `D2` =
/// requested stack size, `D3` = param buffer, `D4` = param buffer
/// length). `D0` = the invoked command's exit code, or `-1` with
/// `IoErr()` set if `seg` isn't a live seglist -- see the module docs'
/// "`RunCommand()`: an overlay, not a nested `Runtime`" section for the
/// full mechanism (issues #8/#156).
fn run_command_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let seg = ctx.cpu.data_register(DataRegister(1));
    let requested_stack = ctx.cpu.data_register(DataRegister(2));
    let param_ptr = ctx.cpu.data_register(DataRegister(3));
    let param_len = ctx.cpu.data_register(DataRegister(4));

    // Same formula as `SegList::entry`/`build_seglist`: the first
    // segment's payload address, immediately past its header. Or, for the
    // Shell's own built-in commands (issue #20), the entry of a segment
    // it registered as internal -- see `dosresident::internal_command_entry`.
    let entry = match ctx.dos.seglists.get(&seg) {
        Some(alloc_addrs) => alloc_addrs[0].wrapping_add(SEG_HEADER_SIZE),
        None => match crate::dosresident::internal_command_entry(&*ctx.mem, ctx.dos, seg) {
            Some(entry) => entry,
            None => {
                ctx.dos.set_io_err(ERROR_OBJECT_NOT_FOUND);
                ctx.cpu.set_data_register(DataRegister(0), (-1i32) as u32);
                return Ok(());
            }
        },
    };

    // The arguments are copied into the Input() buffer below, so they
    // must lie inside guest memory: a length past it cannot be a real
    // argument string, and must not make the host allocate gigabytes.
    if !ctx.mem.is_mapped(param_ptr, param_len) {
        ctx.dos.set_io_err(ERROR_LINE_TOO_LONG);
        ctx.cpu.set_data_register(DataRegister(0), (-1i32) as u32);
        return Ok(());
    }

    let stack_size = requested_stack.max(MIN_STACK_SIZE);
    let stack_base = match ctx.heap.alloc(ctx.mem, stack_size) {
        Ok(addr) => addr,
        Err(_) => {
            ctx.dos.set_io_err(ERROR_NO_FREE_STORE);
            ctx.cpu.set_data_register(DataRegister(0), (-1i32) as u32);
            return Ok(());
        }
    };
    let stack_top = stack_base.wrapping_add(stack_size);

    // Save every bit of per-task/register state this overlay is about
    // to repoint, to restore once the invoked command returns -- same
    // fields `crate::exectask`'s `StackSwap` handler saves/restores for
    // the same reason (an in-place stack swap within this one task, no
    // new `Task` struct). `A7` here still holds the return address this
    // very `RunCommand` call's own `jsr` pushed (`Runtime::run`'s
    // generic post-dispatch `rts` hasn't run yet) -- exactly the value
    // a real CPU's `SP` would hold at this point too.
    let task = ctx.current_task;
    let old_a7 = ctx.cpu.address_register(AddressRegister(7));
    let old_a6 = ctx.cpu.address_register(AddressRegister(6));
    // A library call keeps D2-D7 and A2-A5 for its caller, and a command is a
    // program that clobbers what it likes, so RunCommand keeps them for it
    // (issue #575). Real Kickstart 3.1 (40.68) and 3.2 do: a program that
    // set them, ran a command that cleared them all with `RunCommand()` and
    // summed them afterwards got all ten back, in Copperline on an A4000 with a
    // 68030 and a 68040. AROS's `AOS_CallEntry`, which starts a command
    // on m68k, does `movem.l d2-d7/a2-a6,-(sp)` first and restores them on the
    // way out (`arch/m68k-all/dos/callentry.S`). The caller's own D2-D4 are
    // RunCommand's arguments, so they come back as they were passed. The other
    // handlers that call guest code through the trampoline (hooks, `RawDoFmt`'s
    // put-char procedure, library vectors) call routines that keep these
    // registers themselves, by the same convention: a command is not one.
    let kept = KeptRegisters::save(ctx.cpu);
    let old_sp_lower = ctx.mem.read_u32(task + TC_SPLOWER);
    let old_sp_upper = ctx.mem.read_u32(task + TC_SPUPPER);
    let old_pr_arguments = ctx.mem.read_u32(task + PR_ARGUMENTS_OFFSET);
    let old_input_buf = std::mem::take(&mut ctx.dos.input_buf);
    let old_input_pos = ctx.dos.input_pos;

    // The invoked command's entry frame, in the same
    // `RunCommand`/`CallEntry` layout `Runtime::new` builds for a
    // top-level run (see `exectask::PR_RETURNADDR_OFFSET`'s doc, and
    // issue #279): the caller's stack pointer -- a real one here, this
    // handler's own `A7` -- then the new stack's reserved size with
    // `pr_ReturnAddr` pointing at it, then the return address one
    // longword below, at the command's initial `sp`. That last
    // longword is `CONTINUATION_STUB_ADDR`, pushed by the
    // `trampoline` call below (which leaves `A7` one longword under
    // `entry_sp` once the generic post-dispatch `rts` has popped the
    // entry address off), so `entry_sp` itself is the size longword.
    let frame_top = stack_top & !3;
    ctx.mem.write_u32(frame_top.wrapping_sub(4), old_a7);
    let entry_sp = frame_top.wrapping_sub(8);
    ctx.mem.write_u32(entry_sp, entry_sp - stack_base);
    ctx.cpu.set_address_register(AddressRegister(7), entry_sp);
    ctx.mem.write_u32(task + TC_SPLOWER, stack_base);
    ctx.mem.write_u32(task + TC_SPUPPER, stack_top);
    // pr_ReturnAddr: the child's own frame while it runs, the caller's
    // again afterwards -- real RunCommand saves and restores it the
    // same way.
    let old_pr_return_addr = ctx.mem.read_u32(task + PR_RETURNADDR_OFFSET);
    ctx.mem.write_u32(task + PR_RETURNADDR_OFFSET, entry_sp);
    // pr_Arguments (see StartConfig::entry's own setup in Runtime::new):
    // a guest startup may read this instead of (or in addition to)
    // A0/D0, so it has to describe the same buffer.
    ctx.mem.write_u32(task + PR_ARGUMENTS_OFFSET, param_ptr);
    // The child's arguments go into the Input() buffer, read from the
    // start, and the caller's buffer comes back when the child returns:
    // RunCommand "takes care of setting up the current input filehandle
    // in such a way that ReadArgs() can be used in the program, and
    // restores the state of the buffering before returning" (autodoc).
    ctx.dos.input_buf = (0..param_len)
        .map(|i| ctx.mem.read_u8(param_ptr.wrapping_add(i)))
        .collect();
    ctx.dos.input_pos = 0;
    ctx.cpu
        .set_address_register(AddressRegister(6), DOS_LIBRARY_BASE);
    // A0/D0 = argptr/argsize verbatim, exactly as RunCommand's caller
    // supplied them -- no copy, no reformatting, matching real
    // RunCommand's documented contract (same convention
    // StartConfig::raw_command_line uses for a top-level run).
    ctx.cpu.set_address_register(AddressRegister(0), param_ptr);
    ctx.cpu.set_data_register(DataRegister(0), param_len);

    if let Some(shadow) = ctx.mem.shadow_mut() {
        // Two words below entry_sp are about to be pushed by trampoline
        // (CONTINUATION_STUB_ADDR, then entry) -- track from *after*
        // those, same reasoning as StackSwap's handler: the generic
        // post-dispatch rts reads the top one before anything else gets
        // a chance to call update_stack_pointer.
        shadow.reset_stack_tracking(stack_base, stack_top, entry_sp.wrapping_sub(8));
    }

    ctx.continuations
        .trampoline(ctx.cpu, ctx.mem, entry, move |ctx| {
            let code = ctx.cpu.data_register(DataRegister(0)) as i32;

            ctx.cpu.set_address_register(AddressRegister(7), old_a7);
            ctx.cpu.set_address_register(AddressRegister(6), old_a6);
            kept.restore(ctx.cpu);
            ctx.mem.write_u32(task + TC_SPLOWER, old_sp_lower);
            ctx.mem.write_u32(task + TC_SPUPPER, old_sp_upper);
            ctx.mem
                .write_u32(task + PR_RETURNADDR_OFFSET, old_pr_return_addr);
            ctx.mem
                .write_u32(task + PR_ARGUMENTS_OFFSET, old_pr_arguments);
            ctx.dos.input_buf = old_input_buf;
            ctx.dos.input_pos = old_input_pos;
            if let Some(shadow) = ctx.mem.shadow_mut() {
                shadow.reset_stack_tracking(old_sp_lower, old_sp_upper, old_a7);
            }
            // Heap corruption freeing a region this handler itself just
            // allocated would be a real host-side bug, not a
            // guest-visible outcome -- fail loudly rather than leak it
            // silently, matching UnLoadSeg's posture for the same class
            // of "this should be impossible" failure.
            ctx.heap
                .free(stack_base)
                .map_err(|e| DispatchError::HandlerFailed {
                    library: "dos.library".to_string(),
                    lvo: -504,
                    handler_name: "RunCommand".to_string(),
                    message: format!(
                        "heap corruption freeing the stack region at {stack_base:#010x}: {e}"
                    ),
                })?;

            ctx.cpu.set_data_register(DataRegister(0), code as u32);
            Ok(())
        });

    Ok(())
}

/// Registers `LoadSeg`/`UnLoadSeg`/`SystemTagList`/`Execute` onto
/// [`DOS_LIBRARY_BASE`], looked up by name through [`DOS_LVOS`] -- same
/// registration style as `dosfile.rs`'s `register_dos_handlers`. Called
/// unconditionally from [`crate::dispatch::Runtime::new`]; these handlers
/// work (failing cleanly) even without a `Vfs`/system runner installed.
pub fn register_dosseg_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    DOS_LIBRARY_BASE,
                    DOS_LVOS,
                    "dos.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in DOS_LVOS: {e}", $name));
        };
    }
    reg!("LoadSeg", loadseg_handler::<C>);
    reg!("UnLoadSeg", unloadseg_handler::<C>);
    reg!("SystemTagList", system_tag_list_handler::<C>);
    reg!("Execute", execute_handler::<C>);
    reg!("RunCommand", run_command_handler::<C>);
}

/// The value a relocation adds to the longword already at `loc`: the
/// target's address for `HUNK_RELOC32`, the displacement from `loc` to the
/// target for `HUNK_RELRELOC32` (see [`loader::RelocKind`]). LoadSeg
/// applied every kind as absolute before issue #360, so a PC-relative
/// reference came out wrong whenever the binary was loaded through it
/// (async `SystemTagList`, `RunCommand`, overlays) rather than run
/// directly.
fn reloc_addend(kind: loader::RelocKind, target_addr: u32, loc: u32) -> u32 {
    match kind {
        loader::RelocKind::Absolute => target_addr,
        loader::RelocKind::PcRelative => target_addr.wrapping_sub(loc),
    }
}

/// Puts back the payload addresses a failed overlay-node load had
/// overwritten in the root's table (`saved[i]` is what slot
/// `first_hunk + i` held before). The new blocks are freed on that path;
/// left set, a later node's relocations would resolve into freed memory,
/// and clearing instead would lose an already-resident node's valid
/// address if this was a reload (issue #360).
fn restore_node_payloads(
    payload_addrs: &mut [Option<u32>],
    first_hunk: usize,
    saved: &[Option<u32>],
) {
    for (i, &old) in saved.iter().enumerate() {
        if let Some(slot) = payload_addrs.get_mut(first_hunk + i) {
            *slot = old;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{CpuType, M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::path::{Path, PathBuf as StdPathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: StdPathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosseg-test-{tag}-{pid}-{n}"));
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
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    /// Builds a minimal single-hunk `HUNK_HEADER` + `HUNK_CODE` +
    /// `HUNK_END` file: `moveq #0,d0 ; rts`. No relocations. Standalone
    /// (doesn't reuse `loader.rs`'s private test helper, which isn't
    /// `pub`), matching "a fixture that loads ANY small hunk executable
    /// as a segment, not tied to a specific real AmigaOS library" per
    /// `docs/plan.md`.
    fn tiny_single_hunk_file() -> Vec<u8> {
        fn u32be(v: u32) -> [u8; 4] {
            v.to_be_bytes()
        }
        let code: &[u8] = &[0x70, 0x00, 0x4E, 0x75]; // moveq #0,d0 ; rts
        let mut buf = Vec::new();
        buf.extend_from_slice(&u32be(0x3F3)); // HUNK_HEADER
        buf.extend_from_slice(&u32be(0)); // no resident names
        buf.extend_from_slice(&u32be(1)); // table_size
        buf.extend_from_slice(&u32be(0)); // first_hunk
        buf.extend_from_slice(&u32be(0)); // last_hunk
        buf.extend_from_slice(&u32be(1)); // hunk 0 size: 1 longword
        buf.extend_from_slice(&u32be(0x3E9)); // HUNK_CODE
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(code);
        buf.extend_from_slice(&u32be(0x3F2)); // HUNK_END
        buf
    }

    /// As [`tiny_single_hunk_file`], but with `code_words` (big-endian
    /// words, so callers can hand-assemble arbitrary instruction
    /// sequences -- e.g. real `FMOVE` opcodes for the `RunCommand`
    /// FPU-inheritance tests below) as the hunk's entire content instead
    /// of a fixed `moveq #0,d0 ; rts`.
    fn hunk_file_from_words(code_words: &[u16]) -> Vec<u8> {
        fn u32be(v: u32) -> [u8; 4] {
            v.to_be_bytes()
        }
        let mut code = Vec::with_capacity(code_words.len() * 2 + 2);
        for &w in code_words {
            code.extend_from_slice(&w.to_be_bytes());
        }
        // A hunk's size is in whole longwords; pad with a trailing NOP
        // (never reached -- it follows this code's own RTS) if the
        // caller's word count is odd.
        if code.len() % 4 != 0 {
            code.extend_from_slice(&0x4E71u16.to_be_bytes());
        }
        let longwords = (code.len() as u32) / 4;
        let mut buf = Vec::new();
        buf.extend_from_slice(&u32be(0x3F3)); // HUNK_HEADER
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(longwords));
        buf.extend_from_slice(&u32be(0x3E9)); // HUNK_CODE
        buf.extend_from_slice(&u32be(longwords));
        buf.extend_from_slice(&code);
        buf.extend_from_slice(&u32be(0x3F2)); // HUNK_END
        buf
    }

    /// Builds a two-hunk (CODE referencing DATA via one `RELOC32`) file,
    /// matching `loader.rs`'s own `inter_hunk_reloc32_targets_second_hunk`
    /// test shape, for exercising cross-segment relocation + BPTR
    /// chaining through `build_seglist`.
    fn two_hunk_file_with_inter_hunk_reloc() -> Vec<u8> {
        fn u32be(v: u32) -> [u8; 4] {
            v.to_be_bytes()
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&u32be(0x3F3)); // HUNK_HEADER
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(2)); // table_size
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(1)); // hunk 0: 1 longword
        buf.extend_from_slice(&u32be(1)); // hunk 1: 1 longword

        // Hunk 0: CODE, one longword (addend 0), RELOC32 -> hunk 1 at
        // offset 0, HUNK_END.
        buf.extend_from_slice(&u32be(0x3E9)); // HUNK_CODE
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(0)); // addend placeholder
        buf.extend_from_slice(&u32be(0x3EC)); // HUNK_RELOC32
        buf.extend_from_slice(&u32be(1)); // one offset
        buf.extend_from_slice(&u32be(1)); // target hunk 1
        buf.extend_from_slice(&u32be(0)); // offset 0 within hunk 0
        buf.extend_from_slice(&u32be(0)); // terminate reloc groups
        buf.extend_from_slice(&u32be(0x3F2)); // HUNK_END

        // Hunk 1: DATA, one longword, no relocs.
        buf.extend_from_slice(&u32be(0x3EA)); // HUNK_DATA
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(0xDEAD_BEEF));
        buf.extend_from_slice(&u32be(0x3F2)); // HUNK_END

        buf
    }

    /// Builds an overlay executable: a root node (one `HUNK_CODE` hunk
    /// shaped like `struct OverlayHeader` -- `oh_Jump`/`oh_Magic` plus
    /// four zeroed loader-filled longwords) terminated by `HUNK_OVERLAY`
    /// (a minimal one-level table, `od = 1`, no ordinates/symbols), then
    /// one overlay node (global hunk 1, one `HUNK_CODE` hunk with a
    /// `RELOC32` targeting hunk 0 -- the *root*, an ancestor outside the
    /// node's own range) terminated by `HUNK_BREAK`. Returns the file
    /// bytes and the byte offset of the node's own `HUNK_HEADER` (what a
    /// real overlay manager would `Seek()` to before calling
    /// `LoadSeg(NULL, table, fh)`).
    fn overlay_root_and_one_node_file() -> (Vec<u8>, usize) {
        fn u32be(v: u32) -> [u8; 4] {
            v.to_be_bytes()
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&u32be(0x3F3)); // HUNK_HEADER
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(2)); // table_size: whole tree = 2 hunks
        buf.extend_from_slice(&u32be(0)); // first_hunk
        buf.extend_from_slice(&u32be(0)); // last_hunk (root is hunk 0 only)
        buf.extend_from_slice(&u32be(6)); // hunk 0 size: 6 longwords

        buf.extend_from_slice(&u32be(0x3E9)); // HUNK_CODE
        buf.extend_from_slice(&u32be(6));
        buf.extend_from_slice(&u32be(0)); // oh_Jump (not executed by this test)
        buf.extend_from_slice(&u32be(0x0000_ABCD)); // oh_Magic
        buf.extend_from_slice(&u32be(0)); // oh_FileHandle (loader-filled)
        buf.extend_from_slice(&u32be(0)); // oh_OVTab (loader-filled)
        buf.extend_from_slice(&u32be(0)); // oh_Segments (loader-filled)
        buf.extend_from_slice(&u32be(0)); // oh_GV (loader-filled)
        buf.extend_from_slice(&u32be(0x3F2)); // HUNK_END

        buf.extend_from_slice(&u32be(0x3F5)); // HUNK_OVERLAY
        buf.extend_from_slice(&u32be(0)); // l = 0 -> table is 1 longword
        buf.extend_from_slice(&u32be(1)); // od = 1 (no ordinates/symtab)

        let node_offset = buf.len();
        buf.extend_from_slice(&u32be(0x3F3)); // HUNK_HEADER (node)
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(2)); // table_size
        buf.extend_from_slice(&u32be(1)); // first_hunk
        buf.extend_from_slice(&u32be(1)); // last_hunk
        buf.extend_from_slice(&u32be(1)); // hunk 1 size: 1 longword

        buf.extend_from_slice(&u32be(0x3E9)); // HUNK_CODE
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(0)); // addend placeholder
        buf.extend_from_slice(&u32be(0x3EC)); // HUNK_RELOC32
        buf.extend_from_slice(&u32be(1)); // one offset
        buf.extend_from_slice(&u32be(0)); // target hunk 0 (root, an ancestor)
        buf.extend_from_slice(&u32be(0)); // offset 0
        buf.extend_from_slice(&u32be(0)); // terminate reloc groups
        buf.extend_from_slice(&u32be(0x3F6)); // HUNK_BREAK

        (buf, node_offset)
    }

    // --- build_seglist unit tests (host-side, no CPU) ---

    #[test]
    fn build_seglist_single_hunk_layout_and_entry() {
        let bytes = tiny_single_hunk_file();
        let file = loader::parse(&bytes).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);

        let seglist = build_seglist(&file, &mut heap, &mut mem).expect("build_seglist");
        assert_eq!(seglist.alloc_addrs.len(), 1);
        let alloc_addr = seglist.alloc_addrs[0];

        // seg_length is the actual (4-byte-aligned) allocation size.
        let seg_length = mem.read_u32(alloc_addr);
        assert_eq!(seg_length, heap.size_of_live_alloc(alloc_addr).unwrap());
        assert!(seg_length >= SEG_HEADER_SIZE + 4);

        // next_seg is 0 (single segment).
        assert_eq!(mem.read_u32(alloc_addr + NEXT_SEG_OFFSET), 0);

        // BPTR points at next_seg; payload starts 4 bytes past that.
        assert_eq!(
            seglist.first_bptr,
            bptr_from_addr(alloc_addr + NEXT_SEG_OFFSET)
        );
        let payload_addr = alloc_addr + SEG_HEADER_SIZE;
        assert_eq!(seglist.entry, payload_addr);

        // Payload content: moveq #0,d0 ; rts.
        assert_eq!(mem.read_u32(payload_addr), 0x7000_4E75);
    }

    #[test]
    fn build_seglist_rejects_a_reserved_size_that_overflows_the_allocation_total() {
        // Code review finding: a hunk's reserved_size (parsed straight
        // from the file's own, unvalidated header size field) could be
        // large enough that SEG_HEADER_SIZE + reserved_size overflows
        // u32. This must fail cleanly as OutOfMemory -- not wrap to a
        // tiny real allocation while some other code path still walks
        // the full, un-wrapped reserved_size (which used to corrupt
        // unrelated heap memory and hang on the write loop).
        let file = HunkFile {
            hunks: vec![loader::Hunk {
                kind: loader::HunkKind::Bss,
                data: Vec::new(),
                reserved_size: u32::MAX as usize,
                memory: loader::HunkMemory::Any,
                relocs: Vec::new(),
                debug_blocks: Vec::new(),
                symbol_blocks: Vec::new(),
            }],
            overlay: None,
        };
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);

        let err = build_seglist(&file, &mut heap, &mut mem).expect_err(
            "a reserved_size this large must be rejected, not silently under-allocated",
        );
        assert!(
            matches!(err, GuestHeapError::OutOfMemory { .. }),
            "expected OutOfMemory, got {err:?}"
        );
    }

    #[test]
    fn build_seglist_multi_hunk_chains_bptr_and_relocates() {
        let bytes = two_hunk_file_with_inter_hunk_reloc();
        let file = loader::parse(&bytes).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);

        let seglist = build_seglist(&file, &mut heap, &mut mem).expect("build_seglist");
        assert_eq!(seglist.alloc_addrs.len(), 2);
        let (seg0, seg1) = (seglist.alloc_addrs[0], seglist.alloc_addrs[1]);

        // Segment 0's next_seg BPTR resolves to segment 1's own BPTR
        // field address.
        let next_bptr = mem.read_u32(seg0 + NEXT_SEG_OFFSET);
        assert_eq!(next_bptr, bptr_from_addr(seg1 + NEXT_SEG_OFFSET));
        // Segment 1 is the end of the chain.
        assert_eq!(mem.read_u32(seg1 + NEXT_SEG_OFFSET), 0);

        // The relocated longword at hunk 0's payload should now hold
        // hunk 1's payload address (0 addend + hunk 1's payload addr).
        let payload0 = seg0 + SEG_HEADER_SIZE;
        let payload1 = seg1 + SEG_HEADER_SIZE;
        assert_eq!(mem.read_u32(payload0), payload1);
        assert_eq!(mem.read_u32(payload1), 0xDEAD_BEEF);

        assert_eq!(seglist.entry, payload0);
    }

    #[test]
    fn build_seglist_zero_fills_bss_hunk() {
        // CODE (1 longword) + BSS (4 longwords), no relocs.
        fn u32be(v: u32) -> [u8; 4] {
            v.to_be_bytes()
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(&u32be(0x3F3));
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(2));
        buf.extend_from_slice(&u32be(0));
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(4));
        buf.extend_from_slice(&u32be(0x3E9));
        buf.extend_from_slice(&u32be(1));
        buf.extend_from_slice(&u32be(0x4E71_4E71));
        buf.extend_from_slice(&u32be(0x3F2));
        buf.extend_from_slice(&u32be(0x3EB)); // HUNK_BSS
        buf.extend_from_slice(&u32be(4));
        buf.extend_from_slice(&u32be(0x3F2));

        let file = loader::parse(&buf).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let seglist = build_seglist(&file, &mut heap, &mut mem).unwrap();

        let bss_payload = seglist.alloc_addrs[1] + SEG_HEADER_SIZE;
        for i in 0..16u32 {
            assert_eq!(mem.read_u8(bss_payload + i), 0);
        }
    }

    // --- DosState::load_seg / unload_seg unit tests ---

    #[test]
    fn load_seg_without_vfs_fails_with_object_not_found() {
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        let err = dos
            .load_seg(&mut heap, &mut mem, "SYS:whatever")
            .unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn load_seg_missing_file_fails_with_object_not_found() {
        let tmp = TempDir::new("loadseg-missing");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos.load_seg(&mut heap, &mut mem, "SYS:nope").unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn load_seg_non_hunk_file_fails_with_file_not_object() {
        let tmp = TempDir::new("loadseg-bad-hunk");
        fs::write(tmp.path().join("junk.bin"), b"not a hunk file at all").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos
            .load_seg(&mut heap, &mut mem, "SYS:junk.bin")
            .unwrap_err();
        assert_eq!(err, ERROR_FILE_NOT_OBJECT);
    }

    #[test]
    fn load_seg_then_unload_seg_round_trips() {
        let tmp = TempDir::new("loadseg-roundtrip");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let free_before = heap.free_bytes();
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let bptr = dos
            .load_seg(&mut heap, &mut mem, "SYS:prog")
            .expect("valid hunk file should LoadSeg");
        assert_ne!(bptr, 0);
        assert!(heap.free_bytes() < free_before);

        dos.unload_seg(&mut heap, &mut mem, bptr)
            .expect("UnLoadSeg of a live seglist should succeed");
        assert_eq!(
            heap.free_bytes(),
            free_before,
            "UnLoadSeg should free everything LoadSeg allocated"
        );
    }

    /// The top-level program is loaded as `LoadSeg` loads one (issue #680): a
    /// program finds the size and next-segment longwords before each
    /// segment, and a segment is a block of a multiple of 8 bytes, as
    /// `AllocMem` makes it. The first hunk reads its own `next_seg` and exits
    /// with it. (An executable packer, the AROS nightly's C: commands, walks
    /// the chain from there and frees its own last segment.)
    #[test]
    fn the_top_level_program_is_a_seglist_a_program_can_walk() {
        let tmp = TempDir::new("top-level-seglist");
        // lea -6(pc),a0 (the next_seg longword, 4 before the code);
        // move.l (a0),d0; rts -- then a DATA hunk to be the next segment.
        let mut full = Vec::new();
        let push = |buf: &mut Vec<u8>, words: &[u32]| {
            for w in words {
                buf.extend_from_slice(&w.to_be_bytes());
            }
        };
        // HUNK_HEADER: no names, table of 2 hunks (first 0, last 1), sizes 2 and 1.
        push(&mut full, &[0x3F3, 0, 2, 0, 1, 2, 1]);
        push(&mut full, &[0x3E9, 2, 0x41FA_FFFA, 0x2010_4E75, 0x3F2]);
        push(&mut full, &[0x3EA, 1, 0xDEAD_BEEF, 0x3F2]);
        fs::write(tmp.path().join("prog"), &full).unwrap();

        let mut rt = Runtime::new(
            M68kCpu::new(),
            FlatMemory::new(0x2_0000),
            StartConfig {
                entry: 0,
                load_end: TRAP_TABLE_END,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.load_top_level_program(&tmp.path().join("prog"))
            .expect("a valid hunk file loads");
        let load = rt.top_level_load_result().expect("a program is loaded");
        assert_eq!(load.hunk_addrs.len(), 2);
        assert_eq!(load.entry, load.hunk_addrs[0]);
        for &payload in &load.hunk_addrs {
            let seg_length = rt.memory().read_u32(payload - SEG_HEADER_SIZE);
            assert_eq!(seg_length % 8, 0, "a block of whole 8-byte units");
            assert_eq!(
                (payload - SEG_HEADER_SIZE) % 8,
                0,
                "the block is 8-byte aligned, as AllocMem's are"
            );
            assert_eq!(
                rt.heap_mut().size_of_live_alloc(payload - SEG_HEADER_SIZE),
                Some(seg_length),
                "seg_length is the block's size: FreeMem(seg, seg_length) works"
            );
        }
        let next = bptr_from_addr(load.hunk_addrs[1] - NEXT_SEG_OFFSET);
        let code = rt.run(&mut Vec::new(), None).expect("the program runs");
        assert_eq!(code as u32, next, "the program read its own next_seg");
    }

    /// `tiny_single_hunk_file` with a `HUNK_SYMBOL` block naming offset 0 `start`.
    fn tiny_file_with_symbol() -> Vec<u8> {
        let mut file = tiny_single_hunk_file();
        let end = file.len() - 4; // before HUNK_END
        let mut symbol = Vec::new();
        symbol.extend_from_slice(&0x3F0u32.to_be_bytes()); // HUNK_SYMBOL
        symbol.extend_from_slice(&2u32.to_be_bytes()); // name: 2 longwords
        symbol.extend_from_slice(b"start\0\0\0");
        symbol.extend_from_slice(&0u32.to_be_bytes()); // value
        symbol.extend_from_slice(&0u32.to_be_bytes()); // end of block
        file.splice(end..end, symbol);
        file
    }

    /// A PC in a program `LoadSeg` loaded is named, by symbol and image; it still is once the
    /// program is unloaded (a report is printed at exit); a live image is preferred to an
    /// unloaded one at the same address; a PC in no image is not named (issue #648).
    #[test]
    fn a_pc_in_a_loaded_image_is_named_even_after_it_is_unloaded() {
        let tmp = TempDir::new("image-locate");
        fs::write(tmp.path().join("prog"), tiny_file_with_symbol()).unwrap();
        fs::write(tmp.path().join("plain"), tiny_single_hunk_file()).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let bptr = dos.load_seg(&mut heap, &mut mem, "SYS:prog").unwrap();
        let payload = dos.seglists[&bptr][0] + SEG_HEADER_SIZE;
        assert_eq!(
            dos.locate_image_pc(payload + 2),
            Some(ImageLocation {
                image: "SYS:prog".to_string(),
                hunk: 0,
                offset: 2,
                location: Some(loader::Location::Symbol {
                    name: "start".to_string(),
                    offset: 2
                }),
            })
        );
        assert_eq!(dos.locate_image_pc(payload + 0x100), None, "past the hunk");

        dos.unload_seg(&mut heap, &mut mem, bptr).unwrap();
        let after = dos
            .locate_image_pc(payload)
            .expect("still named once unloaded");
        assert_eq!(after.image, "SYS:prog");

        // The heap hands the same addresses out again: the live image wins.
        let again = dos.load_seg(&mut heap, &mut mem, "SYS:plain").unwrap();
        assert_eq!(dos.seglists[&again][0] + SEG_HEADER_SIZE, payload);
        let live = dos.locate_image_pc(payload).unwrap();
        assert_eq!(
            (live.image.as_str(), live.hunk, live.offset),
            ("SYS:plain", 0, 0)
        );
        assert_eq!(
            live.location, None,
            "no symbols, no lines: image and offset only"
        );
    }

    // --- Overlay executables: DosState::load_seg / load_overlay_node ---

    #[test]
    fn load_seg_overlay_root_patches_header_and_loads_node_on_demand() {
        let tmp = TempDir::new("loadseg-overlay");
        let (bytes, node_offset) = overlay_root_and_one_node_file();
        fs::write(tmp.path().join("prog"), &bytes).unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let root_bptr = dos
            .load_seg(&mut heap, &mut mem, "SYS:prog")
            .expect("overlay root should LoadSeg");
        assert_ne!(root_bptr, 0);

        let alloc_addrs = dos.seglists.get(&root_bptr).unwrap().clone();
        assert_eq!(alloc_addrs.len(), 1, "root node has one hunk");
        let hunk0_payload = alloc_addrs[0] + SEG_HEADER_SIZE;

        assert_eq!(
            mem.read_u32(hunk0_payload + 4),
            0x0000_ABCD,
            "oh_Magic must be left untouched by the loader"
        );
        let fh_bptr = mem.read_u32(hunk0_payload + 8);
        let ovtab_addr = mem.read_u32(hunk0_payload + 0xc);
        let segments_bptr = mem.read_u32(hunk0_payload + 0x10);
        assert_ne!(fh_bptr, 0, "oh_FileHandle should be loader-patched");
        assert_ne!(ovtab_addr, 0, "oh_OVTab should be loader-patched");
        assert_ne!(segments_bptr, 0, "oh_Segments should be loader-patched");

        // oh_OVTab's payload is the raw HUNK_OVERLAY table verbatim: [od=1].
        assert_eq!(mem.read_u32(ovtab_addr), 1);

        let segments_addr = addr_from_bptr(segments_bptr);
        assert_ne!(
            mem.read_u32(segments_addr),
            0,
            "slot 0 (root, already loaded) should be populated"
        );
        assert_eq!(
            mem.read_u32(segments_addr + 4),
            0,
            "slot 1 (node, not yet loaded) should still be zero"
        );

        // Simulate the overlay manager: Seek fh to the node's file
        // offset, then LoadSeg(NULL, table, fh) -- the exact D1=0/D2/D3
        // convention confirmed against a real overlay manager's
        // disassembly (see the module docs).
        let fh_addr = addr_from_bptr(fh_bptr);
        dos.seek(fh_addr, node_offset as i32, OFFSET_BEGINNING)
            .expect("seek to the node's HUNK_HEADER should succeed");
        let node_bptr = dos
            .load_overlay_node(&mut heap, &mut mem, segments_bptr, fh_bptr)
            .expect("overlay node should load");
        assert_ne!(node_bptr, 0);

        assert_eq!(
            mem.read_u32(segments_addr + 4),
            node_bptr,
            "the global segment table's slot 1 should now hold the node's own BPTR"
        );

        // The node's RELOC32 (offset 0, target hunk 0) should have
        // resolved against the *root's* payload address -- a
        // cross-node relocation against an already-resident ancestor
        // hunk, the whole point of the shared global segment table.
        let node_payload = addr_from_bptr(node_bptr) + NEXT_SEG_OFFSET;
        assert_eq!(
            mem.read_u32(node_payload),
            hunk0_payload,
            "reloc against ancestor hunk 0 should resolve to its payload address"
        );
    }

    /// A node numbered over a root hunk would replace that hunk's segment and
    /// address; it is refused (issue #655), and the root's slot is untouched.
    #[test]
    fn an_overlay_node_numbered_over_a_root_hunk_is_refused() {
        let tmp = TempDir::new("overlay-over-root");
        let (mut bytes, node_offset) = overlay_root_and_one_node_file();
        // The node's HUNK_HEADER: [$3F3, names, table_size, first, last, ...]:
        // number its one hunk 0, the root's.
        bytes[node_offset + 12..node_offset + 16].copy_from_slice(&0u32.to_be_bytes());
        bytes[node_offset + 16..node_offset + 20].copy_from_slice(&0u32.to_be_bytes());
        fs::write(tmp.path().join("prog"), &bytes).unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let root_bptr = dos.load_seg(&mut heap, &mut mem, "SYS:prog").unwrap();
        let hunk0_payload = dos.seglists[&root_bptr][0] + SEG_HEADER_SIZE;
        let fh_bptr = mem.read_u32(hunk0_payload + 8);
        let segments_bptr = mem.read_u32(hunk0_payload + 0x10);
        let slot0 = mem.read_u32(addr_from_bptr(segments_bptr));

        dos.seek(
            addr_from_bptr(fh_bptr),
            node_offset as i32,
            OFFSET_BEGINNING,
        )
        .unwrap();
        let err = dos
            .load_overlay_node(&mut heap, &mut mem, segments_bptr, fh_bptr)
            .unwrap_err();
        assert_eq!(err, ERROR_FILE_NOT_OBJECT);
        assert_eq!(
            mem.read_u32(addr_from_bptr(segments_bptr)),
            slot0,
            "the root's own segment is still there"
        );
    }

    /// A writable FFS image mounted as `DH0:`, with `bytes` stored in it as
    /// `DH0:prog`.
    fn dos_with_program_on_image(
        bytes: &[u8],
        heap: &mut GuestHeap,
        mem: &mut FlatMemory,
    ) -> DosState {
        let disk = crate::diskimage::MemBlockDevice::from_bytes(
            crate::ffsvol::tests::build_test_volume(),
            false,
        );
        let vol = crate::ffsvol::FfsVolume::open(
            std::rc::Rc::new(std::cell::RefCell::new(disk)),
            true,
            None,
        )
        .unwrap();
        let tmp = std::env::temp_dir();
        let mut dos = DosState::new(Some(vfs_over(&tmp)));
        dos.mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
            .unwrap();
        let fh = addr_from_bptr(
            dos.open(heap, mem, "DH0:prog", crate::dosfile::MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, bytes).unwrap(), bytes.len());
        assert!(dos.close(heap, fh));
        dos
    }

    #[test]
    fn an_overlay_executable_on_a_disk_image_loads_its_nodes_from_the_image() {
        let (bytes, node_offset) = overlay_root_and_one_node_file();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x1_0000);
        let mut dos = dos_with_program_on_image(&bytes, &mut heap, &mut mem);

        let root_bptr = dos
            .load_seg(&mut heap, &mut mem, "DH0:prog")
            .expect("an overlay root loads off an image");
        let hunk0_payload = dos.seglists[&root_bptr][0] + SEG_HEADER_SIZE;
        let fh_bptr = mem.read_u32(hunk0_payload + 8);
        let segments_bptr = mem.read_u32(hunk0_payload + 0x10);
        assert_ne!(fh_bptr, 0, "oh_FileHandle is a real handle on the image");
        let segments_addr = addr_from_bptr(segments_bptr);
        assert_eq!(
            mem.read_u32(segments_addr + 4),
            0,
            "the node isn't loaded yet"
        );

        // What the manager does: `Seek` the handle to the node, then ask.
        let fh_addr = addr_from_bptr(fh_bptr);
        dos.seek(fh_addr, node_offset as i32, OFFSET_BEGINNING)
            .expect("the handle seeks in the image");
        let node_bptr = dos
            .load_overlay_node(&mut heap, &mut mem, segments_bptr, fh_bptr)
            .expect("the node loads from the image");
        assert_eq!(mem.read_u32(segments_addr + 4), node_bptr);
        let node_payload = addr_from_bptr(node_bptr) + NEXT_SEG_OFFSET;
        assert_eq!(mem.read_u32(node_payload), hunk0_payload);

        // Unloading the root closes the manager's handle on the image.
        dos.unload_seg(&mut heap, &mut mem, root_bptr).unwrap();
        assert!(dos.read(fh_addr, 1).is_err(), "oh_FileHandle was closed");
    }

    #[test]
    fn a_refused_overlay_root_on_an_image_leaves_no_file_open() {
        let (mut bytes, _) = overlay_root_and_one_node_file();
        // Spoil oh_Magic so the root is refused after its file was opened.
        let at = bytes
            .windows(4)
            .position(|w| w == [0, 0, 0xAB, 0xCD])
            .unwrap();
        bytes[at..at + 4].copy_from_slice(&[0, 0, 0, 0]);
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x1_0000);
        let mut dos = dos_with_program_on_image(&bytes, &mut heap, &mut mem);
        assert_eq!(
            dos.load_seg(&mut heap, &mut mem, "DH0:prog"),
            Err(ERROR_FILE_NOT_OBJECT)
        );
        assert!(dos.handles.is_empty(), "the root's file handle was closed");
    }

    #[test]
    fn load_overlay_node_unknown_table_fails_with_object_not_found() {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x2000);
        let mut dos = DosState::new(None);
        let err = dos
            .load_overlay_node(&mut heap, &mut mem, 0x1234, 0x5678)
            .unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn unload_seg_of_zero_is_a_no_op() {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        dos.unload_seg(&mut heap, &mut mem, 0)
            .expect("UnLoadSeg(0) is a no-op");
    }

    #[test]
    fn unload_seg_of_unknown_bptr_fails_loudly() {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        let err = dos.unload_seg(&mut heap, &mut mem, 0x1234).unwrap_err();
        assert!(err.contains("0x00001234") || err.to_lowercase().contains("seglist"));
    }

    // --- System()/Execute() unit tests ---

    #[test]
    fn system_without_runner_returns_minus_one_with_ioerr() {
        let tmp = TempDir::new("system-no-runner");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let code = dos.system("SYS:prog", true, &HashMap::new());
        assert_eq!(code, -1);
        assert_eq!(dos.io_err(), ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn system_unresolvable_program_returns_minus_one() {
        let mut dos = DosState::new(None);
        let code = dos.system("SYS:nope", true, &HashMap::new());
        assert_eq!(code, -1);
        assert_eq!(dos.io_err(), ERROR_OBJECT_NOT_FOUND);
    }

    /// A runtime state with the FFS test volume mounted as `DH0:`, and a
    /// runner that records what it is asked to run.
    /// What a recording runner was asked to run: the program and the device
    /// directory the command starts in.
    type Asked = std::rc::Rc<std::cell::RefCell<Vec<(ProgramSource, Option<(usize, u32)>)>>>;

    fn device_system() -> (DosState, Asked) {
        let disk = crate::diskimage::MemBlockDevice::from_bytes(
            crate::ffsvol::tests::build_test_volume(),
            false,
        );
        let vol = crate::ffsvol::FfsVolume::open(
            std::rc::Rc::new(std::cell::RefCell::new(disk)),
            false,
            None,
        )
        .unwrap();
        let tmp = std::env::temp_dir();
        let mut dos = DosState::new(Some(vfs_over(&tmp)));
        dos.mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
            .unwrap();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = seen.clone();
        dos.system_runner = Some(Box::new(move |req: &SystemRequest| {
            log.borrow_mut().push((req.program.clone(), req.device_cwd));
            7
        }));
        (dos, seen)
    }

    #[test]
    fn system_runs_a_program_stored_on_a_device_volume_from_its_bytes() {
        let (mut dos, seen) = device_system();
        assert_eq!(
            dos.system("DH0:sub/nested.txt a b", true, &HashMap::new()),
            7
        );
        let seen = seen.borrow();
        let (program, _) = &seen[0];
        let ProgramSource::Device { name, bytes } = program else {
            panic!("expected a device program, got {program:?}");
        };
        assert_eq!(name, "DH0:sub/nested.txt");
        assert_eq!(bytes, b"nested content");
        assert_eq!(program.file_name(), "nested.txt");
        assert_eq!(program.device_dir().as_deref(), Some("DH0:sub/"));
    }

    #[test]
    fn a_bare_command_name_is_looked_for_in_the_device_current_directory() {
        let (mut dos, seen) = device_system();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x8000);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", crate::doslock::SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        assert_eq!(dos.system("nested.txt", true, &HashMap::new()), 7);
        let seen = seen.borrow();
        let ProgramSource::Device { name, .. } = &seen[0].0 else {
            panic!("expected a device program");
        };
        assert_eq!(name, "DH0:sub/nested.txt");
        assert!(
            seen[0].1.is_some(),
            "the child starts in the device directory"
        );
    }

    #[test]
    fn a_command_is_found_through_c_when_c_is_assigned_onto_a_device_volume() {
        let (mut dos, seen) = device_system();
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("C", vec!["DH0:sub".to_string()]);
        // A bare name is looked for in the current directory (on the host,
        // where there is nothing), then in C:.
        assert_eq!(dos.system("nested.txt x", true, &HashMap::new()), 7);
        assert_eq!(dos.system("C:nested.txt", true, &HashMap::new()), 7);
        let seen = seen.borrow();
        for (program, _) in seen.iter() {
            let ProgramSource::Device { name, bytes } = program else {
                panic!("expected a device program, got {program:?}");
            };
            assert_eq!(name, "DH0:sub/nested.txt", "the path it has on the volume");
            assert_eq!(bytes, b"nested content");
            assert_eq!(program.device_dir().as_deref(), Some("DH0:sub/"));
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn a_multi_assign_c_is_searched_across_the_host_and_an_image_in_order() {
        let (mut dos, seen) = device_system();
        let host = format!("volamos-multi-c-{}", std::process::id());
        let host_path = std::env::temp_dir().join(&host);
        fs::write(&host_path, tiny_single_hunk_file()).unwrap();
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("C", vec!["SYS:".to_string(), "DH0:sub".to_string()]);
        // On the host (the first target)...
        assert_eq!(dos.system(&host, true, &HashMap::new()), 7);
        // ...and, not being there, on the image (the second).
        assert_eq!(dos.system("nested.txt", true, &HashMap::new()), 7);
        // Nowhere.
        assert_eq!(dos.system("nowhere-at-all", true, &HashMap::new()), -1);
        fs::remove_file(&host_path).unwrap();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert!(matches!(&seen[0].0, ProgramSource::Host(p) if p.ends_with(&host)));
        assert!(
            matches!(&seen[1].0, ProgramSource::Device { name, .. } if name == "DH0:sub/nested.txt")
        );
    }

    #[test]
    fn a_multi_assign_c_skips_a_directory_and_can_start_on_the_image() {
        let (mut dos, seen) = device_system();
        let dir = std::env::temp_dir().join(format!("volamos-multi-dir-{}", std::process::id()));
        fs::create_dir_all(dir.join("readme.txt")).unwrap();
        let sys_dir = format!("SYS:{}", dir.file_name().unwrap().to_string_lossy());
        // The host's `readme.txt` is a directory: not a program, so on to the
        // image, which has one.
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("C", vec![sys_dir, "DH0:".to_string()]);
        let first = dos.system("readme.txt", true, &HashMap::new());
        // Image first: its program is found before the host is looked at.
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("C", vec!["DH0:sub".to_string(), "SYS:".to_string()]);
        let second = dos.system("nested.txt", true, &HashMap::new());
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!((first, second), (7, 7));
        let seen = seen.borrow();
        assert!(
            matches!(&seen[0].0, ProgramSource::Device { name, .. } if name == "DH0:readme.txt")
        );
        assert!(
            matches!(&seen[1].0, ProgramSource::Device { name, .. } if name == "DH0:sub/nested.txt")
        );
    }

    #[test]
    fn a_bare_command_is_looked_for_in_the_command_path_before_c() {
        let (mut dos, seen) = device_system();
        // C: has it too (the same file), and the path is searched first.
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("C", vec!["DH0:".to_string()]);
        dos.command_dirs = vec!["DH0:sub".to_string()];
        assert_eq!(dos.system("nested.txt", true, &HashMap::new()), 7);
        // Not in the path: on to C:.
        assert_eq!(dos.system("readme.txt", true, &HashMap::new()), 7);
        // Nowhere.
        assert_eq!(dos.system("nowhere-at-all", true, &HashMap::new()), -1);
        let seen = seen.borrow();
        let names: Vec<_> = seen.iter().map(|(p, _)| p.display()).collect();
        assert_eq!(names, ["DH0:sub/nested.txt", "DH0:readme.txt"]);
    }

    #[test]
    fn a_name_with_a_slash_is_not_looked_for_in_the_command_path() {
        let (mut dos, seen) = device_system();
        dos.command_dirs = vec!["DH0:".to_string()];
        // `sub/nested.txt` is in `DH0:`, but `sub/...` is relative to the
        // current directory, which is not on the image.
        assert_eq!(dos.system("sub/nested.txt", true, &HashMap::new()), -1);
        assert!(seen.borrow().is_empty());
    }

    #[test]
    fn the_current_directory_comes_before_the_command_path_and_dirs_are_in_order() {
        let (mut dos, seen) = device_system();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x8000);
        // Both directories hold a `nested.txt`? Only `sub` does; `DH0:` has
        // `readme.txt`. The path lists the root first, so `readme.txt` is
        // found there, and `nested.txt` after it, in `sub`.
        dos.command_dirs = vec!["DH0:".to_string(), "DH0:sub".to_string()];
        assert_eq!(dos.system("readme.txt", true, &HashMap::new()), 7);
        assert_eq!(dos.system("nested.txt", true, &HashMap::new()), 7);
        // With the current directory on the volume, a name there wins over
        // the path (`sub` is current: its own `nested.txt`).
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", crate::doslock::SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        dos.command_dirs = vec!["DH0:".to_string()];
        assert_eq!(dos.system("nested.txt", true, &HashMap::new()), 7);
        let seen = seen.borrow();
        let names: Vec<_> = seen.iter().map(|(p, _)| p.display()).collect();
        assert_eq!(
            names,
            ["DH0:readme.txt", "DH0:sub/nested.txt", "DH0:sub/nested.txt"]
        );
    }

    #[test]
    fn a_host_directory_in_the_command_path_is_searched_and_skips_a_directory() {
        let (mut dos, seen) = device_system();
        let dir = std::env::temp_dir().join(format!("volamos-cmdpath-{}", std::process::id()));
        fs::create_dir_all(dir.join("both")).unwrap(); // a directory, not a command
        fs::write(dir.join("hostcmd"), tiny_single_hunk_file()).unwrap();
        let sys_dir = format!("SYS:{}", dir.file_name().unwrap().to_string_lossy());
        dos.command_dirs = vec![sys_dir, "DH0:".to_string()];
        let host = dos.system("hostcmd", true, &HashMap::new());
        // `both` is a directory in the first path entry: not a command, so
        // the search goes on (and finds nothing named so on the image).
        let dir_only = dos.system("both", true, &HashMap::new());
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!((host, dir_only), (7, -1));
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        assert!(matches!(&seen[0].0, ProgramSource::Host(p) if p.ends_with("hostcmd")));
    }

    /// A process task with a CLI, for the command path's guest list.
    fn process_with_cli(mem: &mut FlatMemory) -> u32 {
        let (task, cli) = (0x6000u32, 0x6100u32);
        mem.write_u8(task + 8, crate::exectask::NT_PROCESS);
        mem.write_u32(task + crate::exectask::PR_CLI_OFFSET, bptr_from_addr(cli));
        task
    }

    #[test]
    fn the_command_path_is_a_cli_command_dir_list_a_guest_can_edit() {
        let (mut dos, _) = device_system();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x8000);
        let task = process_with_cli(&mut mem);
        let failed = dos.seed_command_dirs(
            &mut heap,
            &mut mem,
            task,
            &[
                "DH0:sub".to_string(),
                "NOPE:x".to_string(),
                "DH0:".to_string(),
            ],
        );
        assert_eq!(
            failed,
            ["NOPE:x"],
            "a directory that can't be locked is left out"
        );
        // What the `Path` command reads: two nodes, in order.
        let head = mem.read_u32(0x6100 + crate::exectask::CLI_COMMAND_DIR_OFFSET);
        assert_ne!(head, 0);
        dos.command_dirs.clear();
        dos.refresh_command_dirs(&mem, task);
        assert_eq!(dos.command_dirs, ["DH0:sub", "DH0:"]);

        // `Path RESET`: the guest empties the list.
        mem.write_u32(0x6100 + crate::exectask::CLI_COMMAND_DIR_OFFSET, 0);
        dos.refresh_command_dirs(&mem, task);
        assert!(dos.command_dirs.is_empty());

        // `Path ADD DH0:sub`: a node with a lock the guest took.
        let lock = dos
            .lock(&mut heap, &mut mem, "DH0:sub", crate::doslock::SHARED_LOCK)
            .unwrap();
        let node = heap.alloc(&mut mem, 8).unwrap();
        mem.write_u32(node, 0);
        mem.write_u32(node + 4, lock);
        mem.write_u32(
            0x6100 + crate::exectask::CLI_COMMAND_DIR_OFFSET,
            bptr_from_addr(node),
        );
        dos.refresh_command_dirs(&mem, task);
        assert_eq!(dos.command_dirs, ["DH0:sub"]);

        // A plain task (no CLI) has no command path, not the last one's.
        mem.write_u8(0x6000 + 8, 1);
        dos.refresh_command_dirs(&mem, task);
        assert!(dos.command_dirs.is_empty());
    }

    #[test]
    fn a_missing_program_on_a_device_volume_is_object_not_found() {
        let (mut dos, seen) = device_system();
        assert_eq!(dos.system("DH0:nothing", true, &HashMap::new()), -1);
        assert_eq!(dos.io_err(), ERROR_OBJECT_NOT_FOUND);
        assert!(seen.borrow().is_empty());
    }

    #[test]
    fn system_with_runner_returns_its_exit_code() {
        let tmp = TempDir::new("system-with-runner");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.system_runner = Some(Box::new(|req: &SystemRequest| {
            assert!(
                matches!(&req.program, ProgramSource::Host(p) if p.ends_with("prog")),
                "{:?}",
                req.program
            );
            assert_eq!(req.args, b"one two \n");
            42
        }));
        let code = dos.system("SYS:prog one two", true, &HashMap::new());
        assert_eq!(code, 42);
    }

    #[test]
    fn system_runs_a_quoted_command_name_and_passes_the_rest_unchanged() {
        let tmp = TempDir::new("system-quotes");
        fs::write(tmp.path().join("my prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.system_runner = Some(Box::new(|req: &SystemRequest| {
            assert!(
                matches!(&req.program, ProgramSource::Host(p) if p.ends_with("my prog")),
                "{:?}",
                req.program
            );
            // Not UTF-8: the bytes are the guest's.
            assert_eq!(req.args, b"\"a  b\" caf\xE9 \n");
            42
        }));
        let code = dos.system(b"\"SYS:my prog\" \"a  b\" caf\xE9", true, &HashMap::new());
        assert_eq!(code, 42);
    }

    fn redirected(line: &str) -> Option<Redirected> {
        strip_redirections(line.as_bytes()).unwrap()
    }

    fn file(name: &str, append: bool) -> Redirect {
        Redirect::File {
            name: name.to_string(),
            append,
        }
    }

    #[test]
    fn redirections_come_off_a_command_line_and_the_rest_is_left_alone() {
        assert_eq!(redirected("echoargs hi there"), None);
        let r = redirected("echoargs hi >RAM:out.txt").unwrap();
        assert_eq!(r.command, b"echoargs hi");
        assert_eq!(r.output, file("RAM:out.txt", false));
        assert_eq!(r.input, Redirect::Default);
        // Appending, input, no space after the operator, `prog>file`, NIL:,
        // and a space after the operator.
        let r = redirected("cmd a>>log.txt <in.txt   b").unwrap();
        assert_eq!(r.command, b"cmd a    b");
        assert_eq!(r.output, file("log.txt", true));
        assert_eq!(r.input, file("in.txt", false));
        let r = redirected("cmd > NIL: < nil:").unwrap();
        assert_eq!((r.output, r.input), (Redirect::Nil, Redirect::Nil));
        assert_eq!(redirected("cmd x>y").unwrap().command, b"cmd x");
    }

    #[test]
    fn a_quoted_operator_is_an_argument_and_the_last_redirection_counts() {
        assert_eq!(redirected(r#"echoargs "a>b" "<c""#), None);
        let r = redirected(r#"cmd ">name with space.txt" >out"#).unwrap();
        assert_eq!(r.command, br#"cmd ">name with space.txt""#.to_vec());
        assert_eq!(r.output, file("out", false));
        let r = redirected("cmd >one >two").unwrap();
        assert_eq!(r.output, file("two", false));
        // A quoted name keeps its spaces and loses its quotes, and its `*`
        // escapes are undone.
        let r = redirected(r#"cmd >"my file""#).unwrap();
        assert_eq!(r.output, file("my file", false));
        assert_eq!(r.command, b"cmd");
        let r = redirected(r#"cmd >"a*"b""#).unwrap();
        assert_eq!(r.output, file(r#"a"b"#, false));
    }

    #[test]
    fn a_redirection_without_a_name_is_a_missing_argument() {
        for line in ["cmd >", "cmd >>", "cmd <", "cmd > >x", "cmd >  "] {
            assert_eq!(
                strip_redirections(line.as_bytes()),
                Err(crate::dosargs::ERROR_REQUIRED_ARG_MISSING),
                "{line:?}"
            );
        }
    }

    #[test]
    fn split_command_line_takes_the_name_as_the_shell_does() {
        // The results of System() on AmigaOS.
        for (line, name, args) in [
            ("prog a b", "prog", "a b \n"),
            ("  prog  a   b  \n", "prog", "a   b \n"),
            ("prog", "prog", "\n"),
            ("prog \"a  b\" c", "prog", "\"a  b\" c \n"),
            ("prog a*b \"c*\"d\"", "prog", "a*b \"c*\"d\" \n"),
            ("\"prog\" a", "prog", "a \n"),
            ("\"prog\"a", "prog", "a \n"),
            ("\"my prog\" a", "my prog", "a \n"),
            // ReadItem's escapes, in the quoted name only.
            ("\"my*\"prog\" a", "my\"prog", "a \n"),
            ("\"my**prog\" a*Nb", "my*prog", "a*Nb \n"),
            ("\"my*Nprog\" a", "my\nprog", "a \n"),
        ] {
            assert_eq!(
                split_command_line(line.as_bytes()),
                Ok((name.to_string(), args.as_bytes().to_vec())),
                "{line:?}"
            );
        }
        for (line, error) in [
            ("", ERROR_OBJECT_NOT_FOUND),
            (" \n", ERROR_OBJECT_NOT_FOUND),
            ("\"\" a", ERROR_OBJECT_NOT_FOUND),
            ("\"my prog a", ERROR_INVALID_COMPONENT_NAME),
            ("\"my prog*\" a", ERROR_INVALID_COMPONENT_NAME),
        ] {
            assert_eq!(split_command_line(line.as_bytes()), Err(error), "{line:?}");
        }
    }

    #[test]
    fn execute_with_runner_returns_dostrue_regardless_of_exit_code() {
        let tmp = TempDir::new("execute-with-runner");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.system_runner = Some(Box::new(|_req: &SystemRequest| 7));
        assert!(dos.execute("SYS:prog", &HashMap::new()));
    }

    #[test]
    fn system_hands_the_runner_a_copy_of_the_callers_local_vars() {
        let tmp = TempDir::new("system-copies-vars");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.local_vars.insert("MIXED".to_string(), b"x".to_vec());
        dos.system_runner = Some(Box::new(|req: &SystemRequest| {
            // Named as the caller spelled it.
            assert_eq!(req.local_vars, [(b"Mixed".to_vec(), b"x".to_vec())]);
            0
        }));
        let names = HashMap::from([("MIXED".to_string(), b"Mixed".to_vec())]);
        assert_eq!(dos.system("SYS:prog", true, &names), 0);
    }

    #[test]
    fn system_with_np_copyvars_false_hands_the_runner_no_vars() {
        let tmp = TempDir::new("system-no-copy-vars");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.local_vars.insert("V".to_string(), b"x".to_vec());
        dos.system_runner = Some(Box::new(|req: &SystemRequest| {
            assert!(req.local_vars.is_empty());
            0
        }));
        assert_eq!(dos.system("SYS:prog", false, &HashMap::new()), 0);
        assert_eq!(
            dos.local_vars.get("V").map(Vec::as_slice),
            Some(&b"x"[..]),
            "the caller keeps its own variables"
        );
    }

    #[test]
    fn execute_hands_the_runner_the_callers_local_vars() {
        let tmp = TempDir::new("execute-copies-vars");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.local_vars.insert("V".to_string(), b"x".to_vec());
        dos.system_runner = Some(Box::new(|req: &SystemRequest| {
            // No node to spell it from: named by its key.
            assert_eq!(req.local_vars, [(b"V".to_vec(), b"x".to_vec())]);
            0
        }));
        assert!(dos.execute("SYS:prog", &HashMap::new()));
    }

    #[test]
    fn execute_without_runner_returns_false_with_ioerr() {
        let mut dos = DosState::new(None);
        assert!(!dos.execute("SYS:prog", &HashMap::new()));
        assert_eq!(dos.io_err(), ERROR_OBJECT_NOT_FOUND);
    }

    // --- End-to-end: LoadSeg/UnLoadSeg via a hand-assembled guest
    // program, matching dosfile.rs's own end-to-end test style. ---

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    fn move_d0_to_d(n: u16) -> u16 {
        0x2000 | (n << 9)
    }

    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }

    const RTS: u16 = 0x4E75;

    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }

    fn patch_imm32(words: &mut [u16], idx: usize, value: u32) {
        words[idx + 1] = (value >> 16) as u16;
        words[idx + 2] = value as u16;
    }

    fn runtime_with_program_and_extra(
        words: &[u16],
        extra_addr: u32,
        extra: &[u8],
        vfs_root: Option<&Path>,
    ) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let load_end = entry + 0x400;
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
        if let Some(root) = vfs_root {
            rt.set_vfs(vfs_over(root));
        }
        rt
    }

    /// As [`runtime_with_program_and_extra`], but with a `--cpu 68020
    /// --fpu`-equivalent core (`M68kCpu::with_config`) instead of the
    /// plain, FPU-less default -- needed by the `RunCommand`
    /// FPU-inheritance tests below, since a real `FMOVE` to/from `FPCR`
    /// traps as an unimplemented F-line instruction on a core with no
    /// FPU fitted at all.
    fn runtime_with_program_and_extra_fpu(
        words: &[u16],
        extra_addr: u32,
        extra: &[u8],
        vfs_root: Option<&Path>,
    ) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let load_end = entry + 0x400;
        let mut rt = Runtime::new(
            M68kCpu::with_config(CpuType::M68020, true),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        if let Some(root) = vfs_root {
            rt.set_vfs(vfs_over(root));
        }
        rt
    }

    /// `FMOVE.L #imm32,FPCR` (`1111 0010 00 111100` + `100` control-reg
    /// select + the 32-bit immediate) -- real 68881/68882/68040/68060
    /// encoding, derived directly from the `m68k` crate's own
    /// `exec_fpu_op0` decoder (`subop` 0x4 = "FMOVE <ea>, control
    /// register", `ctrl_sel` bit 2 = FPCR, `<ea>` mode 111/reg 100 =
    /// immediate) rather than from memory, so this is guaranteed to
    /// match what the crate this runtime actually embeds will execute.
    fn fmove_imm_to_fpcr(value: u32) -> [u16; 4] {
        [0xF23C, 0x9000, (value >> 16) as u16, value as u16]
    }

    /// `FMOVE.L FPCR,Dn` -- same derivation as [`fmove_imm_to_fpcr`],
    /// `subop` 0x5 ("FMOVE control register, <ea>"), `<ea>` mode
    /// 000/reg `n` = data-register direct.
    fn fmove_fpcr_to_d(n: u16) -> [u16; 2] {
        [0xF200 | n, 0xB000]
    }

    // --- RunCommand (issues #8/#156): overlays the calling process,
    // inheriting and propagating back real CPU register state (FPCR/
    // FPSR included) -- not a nested Runtime with a fresh CpuCore. ---

    #[test]
    #[allow(clippy::vec_init_then_push)] // one `.push()` per word, each commented -- see execmem.rs's own tests for the convention
    fn run_command_of_an_unknown_seg_fails_cleanly_without_running_anything() {
        // D1 = an address that was never returned by LoadSeg -- same
        // "couldn't run it" ERROR_OBJECT_NOT_FOUND bucket System()/
        // Execute() use for an equivalent failure.
        let mut words = Vec::new();
        words.push(move_imm_to_d(1)); // D1 = bogus seg BPTR
        words.push(0x1234);
        words.push(0x5678);
        words.push(move_imm_to_d(2)); // D2 = stack size (irrelevant)
        words.push(0);
        words.push(8192);
        words.push(move_imm_to_d(3)); // D3 = paramptr
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(4)); // D4 = paramlen
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -504); // RunCommand
        words.push(RTS);

        let mut rt = runtime_with_program_and_extra(&words, 0, &[], None);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(
            code, -1,
            "an unknown seg should fail cleanly, not run anything"
        );
    }

    #[test]
    #[allow(clippy::vec_init_then_push)] // one `.push()` per word, each commented
    fn run_command_rejects_arguments_past_guest_memory() {
        // The arguments are copied into the Input() buffer, so a length
        // reaching past guest memory has to fail before the host tries to
        // allocate and copy it. The child would exit with 42.
        let child_words = [move_imm_to_d(0), 0, 42, RTS];
        let tmp = TempDir::new("args-past-memory");
        fs::write(tmp.path().join("child"), hunk_file_from_words(&child_words)).unwrap();
        let name = b"SYS:child\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name ptr (patched below)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg
        words.push(move_d0_to_d(1)); // D1 = seglist BPTR
        words.push(move_imm_to_d(2)); // D2 = stack size
        words.push(0);
        words.push(8192);
        words.push(move_imm_to_d(3)); // D3 = paramptr
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(4)); // D4 = paramlen: 4 GB
        words.push(0xFFFF);
        words.push(0xFF00);
        push_jsr(&mut words, 6, -504); // RunCommand
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(
            code, -1,
            "RunCommand should refuse the length, not run the child"
        );
    }

    #[test]
    fn run_command_keeps_the_callers_registers_when_the_command_clobbers_them() {
        // A library call keeps D2-D7 and A2-A5; only D0, D1, A0 and A1 are
        // scratch. AROS's `AOS_CallEntry`, which RunCommand runs a command
        // through on m68k, does `movem.l d2-d7/a2-a6,-(sp)` and back, and real
        // Kickstart 3.1 and 3.2 return all of them. Child: clears all ten.
        // Parent: puts 1, 2, 4 in D5-D7 and 8, 16, 32, 64 in A2-A5, calls
        // RunCommand (with D2-D4 as its arguments), and exits with the sum of
        // D5-D7 and A2-A5 plus 128 if D2-D4 are what it passed.
        let mut child_words = vec![
            0x7400, // moveq #0,d2
            0x7600, // moveq #0,d3
            0x7800, // moveq #0,d4
            0x7A00, // moveq #0,d5
            0x7C00, // moveq #0,d6
            0x7E00, // moveq #0,d7
            0x95CA, // suba.l a2,a2
            0x97CB, // suba.l a3,a3
            0x99CC, // suba.l a4,a4
            0x9BCD, // suba.l a5,a5
        ];
        child_words.push(RTS);
        let tmp = TempDir::new("runcommand-registers");
        fs::write(tmp.path().join("child"), hunk_file_from_words(&child_words)).unwrap();
        let name = b"SYS:child\0";

        let mut words = vec![
            0x7A01, // moveq #1,d5
            0x7C02, // moveq #2,d6
            0x7E04, // moveq #4,d7
            0x347C, 8, // movea.w #8,a2
            0x367C, 16, // movea.w #16,a3
            0x387C, 32, // movea.w #32,a4
            0x3A7C, 64, // movea.w #64,a5
        ];
        let name_idx = words.len();
        words.extend_from_slice(&[move_imm_to_d(1), 0, 0]); // D1 = name (patched below)
        push_jsr(&mut words, 6, -150); // LoadSeg(a6): D0 = BPTR
        words.push(move_d0_to_d(1)); // D1 = seglist
        words.extend_from_slice(&[move_imm_to_d(2), 0, 8192]); // D2 = stack size
        let param_idx = words.len();
        words.extend_from_slice(&[move_imm_to_d(3), 0, 0]); // D3 = paramptr (patched below)
        words.extend_from_slice(&[move_imm_to_d(4), 0, 3]); // D4 = paramlen
        push_jsr(&mut words, 6, -504); // RunCommand(a6)
        words.extend_from_slice(&[
            0x7000, // moveq #0,d0
            0xD085, // add.l d5,d0
            0xD086, // add.l d6,d0
            0xD087, // add.l d7,d0
            0xD08A, // add.l a2,d0
            0xD08B, // add.l a3,d0
            0xD08C, // add.l a4,d0
            0xD08D, // add.l a5,d0
            0x0C82, 0, 8192,   // cmpi.l #8192,d2
            0x6616, // bne.s done
        ]);
        let cmp_d3_idx = words.len();
        words.extend_from_slice(&[
            0x0C83, 0, 0,      // cmpi.l #paramptr,d3 (patched below)
            0x660E, // bne.s done
            0x0C84, 0, 3,      // cmpi.l #3,d4
            0x6606, // bne.s done
            0x0680, 0, 128, // addi.l #128,d0
        ]);
        words.push(RTS); // done:
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, param_idx, name_addr);
        patch_imm32(&mut words, cmp_d3_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code,
            (1 + 2 + 4 + 8 + 16 + 32 + 64) + 128,
            "D5-D7 and A2-A5 as the caller left them, and D2-D4 as it passed them"
        );
    }

    #[test]
    fn run_command_child_inherits_the_callers_fpcr() {
        // Child: FMOVE.L FPCR,D0 ; RTS -- reports back, as its own exit
        // code, whatever FPCR it saw at startup. If RunCommand ran it on
        // a brand-new CpuCore (the pre-#156 behavior), this would always
        // read 0 regardless of what the parent set below.
        let mut child_words = Vec::new();
        child_words.extend_from_slice(&fmove_fpcr_to_d(0));
        child_words.push(RTS);
        let tmp = TempDir::new("fpu-inherit");
        fs::write(tmp.path().join("child"), hunk_file_from_words(&child_words)).unwrap();
        let name = b"SYS:child\0";

        // Confined to the exception-enable byte (bits 8-15) -- real
        // 68881/68882/68040/68060 silicon reads FPCR's bits 16-31 back
        // as 0 regardless of what's written there, so a marker value up
        // there would only prove this crate's own FPCR storage doesn't
        // mask it (which it currently doesn't, but isn't architecturally
        // guaranteed to stay that way), not that this test is checking
        // real, writable FPCR state.
        const MARKER: u32 = 0x1000;
        let mut words = Vec::new();
        words.extend_from_slice(&fmove_imm_to_fpcr(MARKER));
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name ptr (patched below)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg(a6): D0 = BPTR
        words.push(move_d0_to_d(1)); // D1 = seglist BPTR
        words.push(move_imm_to_d(2)); // D2 = requested stack size
        words.push(0);
        words.push(8192);
        words.push(move_imm_to_d(3)); // D3 = paramptr (unused by the child)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(4)); // D4 = paramlen
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -504); // RunCommand(a6): D0 = child's exit code
        words.push(RTS); // exit code = whatever RunCommand (the child) left in D0

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra_fpu(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(
            code, MARKER as i32,
            "the invoked command should inherit the caller's FPCR, not a freshly-reset one"
        );
    }

    #[test]
    fn run_command_child_writes_to_fpcr_propagate_back_to_the_caller() {
        // Child: FMOVE.L #MARKER,FPCR ; RTS -- leaves a distinctive
        // value in FPCR and exits (D0 is whatever it happened to be,
        // irrelevant to this test). If RunCommand ran it on a brand-new
        // CpuCore (the pre-#156 behavior) that's discarded on return,
        // the caller's own FPCR would never see this write at all.
        // See the sibling test above for why this stays confined to the
        // exception-enable byte (bits 8-15), the part real FPU silicon
        // actually keeps rather than masking to 0.
        const CHILD_MARKER: u32 = 0x5000;
        let mut child_words = Vec::new();
        child_words.extend_from_slice(&fmove_imm_to_fpcr(CHILD_MARKER));
        child_words.push(RTS);
        let tmp = TempDir::new("fpu-propagate");
        fs::write(tmp.path().join("child"), hunk_file_from_words(&child_words)).unwrap();
        let name = b"SYS:child\0";

        let mut words = Vec::new();
        words.extend_from_slice(&fmove_imm_to_fpcr(0x1000)); // parent's own starting FPCR
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg
        words.push(move_d0_to_d(1));
        words.push(move_imm_to_d(2));
        words.push(0);
        words.push(8192);
        words.push(move_imm_to_d(3));
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(4));
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -504); // RunCommand
        words.extend_from_slice(&fmove_fpcr_to_d(0)); // D0 = caller's FPCR now
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra_fpu(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(
            code, CHILD_MARKER as i32,
            "the invoked command's FPCR write should still be in effect once RunCommand \
             returns to its caller -- same CPU, not a discarded nested one"
        );
    }

    #[test]
    #[allow(clippy::vec_init_then_push)] // one `.push()` per word, each commented
    fn run_command_resets_readargs_cursor_for_the_child_instead_of_inheriting_the_callers() {
        // The parent calls ReadArgs on *its own* command line first,
        // advancing DosState::input_pos partway (here, all the way)
        // into the parent's buffer. Without resetting that cursor for
        // the child (DosState::input_pos is one cursor per process,
        // see crate::dosargs's module doc), the child's own ReadArgs
        // call would start wherever the parent's left off, typically
        // past the end of the *child's* entirely different buffer,
        // silently parsing it as empty. Caught by code review (issue
        // #156 follow-up), not by any corpus program before this.
        let tmp = TempDir::new("cmdline-pos");

        // extra's layout, all at a single fixed, known base address
        // (extra_addr, below) in the *parent's* own loaded region --
        // the child's own code can reference these addresses directly
        // as plain immediates (no relocation needed: they don't depend
        // on wherever LoadSeg ends up placing the child's own seglist).
        const TEMPLATE: &[u8] = b"ARG\0";
        const CHILD_CMDLINE: &[u8] = b"CHILD_TOKEN\n";
        const NAME: &[u8] = b"SYS:child\0";
        let template_offset = 0u32;
        let array_offset = 4u32; // must be 4-aligned; TEMPLATE is exactly 4 bytes
        let child_cmdline_offset = array_offset + 4;
        let name_offset = child_cmdline_offset + CHILD_CMDLINE.len() as u32;
        let mut extra = Vec::new();
        extra.extend_from_slice(TEMPLATE);
        extra.extend_from_slice(&[0u8; 4]); // array slot, zeroed
        extra.extend_from_slice(CHILD_CMDLINE);
        extra.extend_from_slice(NAME);

        // Child: ReadArgs("ARG", array, 0) against *its own* cmdline
        // (set by RunCommand below), then RTS -- the parent inspects
        // the array slot's content directly afterward (see below),
        // so the child's own D0/exit code doesn't matter here.
        let mut child_words = Vec::new();
        child_words.push(move_imm_to_d(1)); // D1 = template ptr (patched below)
        child_words.push(0);
        child_words.push(0);
        child_words.push(move_imm_to_d(2)); // D2 = array ptr (patched below)
        child_words.push(0);
        child_words.push(0);
        child_words.push(move_imm_to_d(3)); // D3 = rdargs (0)
        child_words.push(0);
        child_words.push(0);
        child_words.push(jsr_disp16(6));
        child_words.push((-798i32) as u16); // ReadArgs(a6)
        child_words.push(RTS);

        let mut words = Vec::new();
        // Parent's own ReadArgs call first, against its own command
        // line ("PARENT_TOKEN", below) -- advances input_pos.
        let parent_template_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        let parent_array_idx = words.len();
        words.push(move_imm_to_d(2));
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(3));
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -798); // ReadArgs(a6) -- the parent's own

        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = "SYS:child" (patched below)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg(a6): D0 = BPTR
        words.push(move_d0_to_d(1)); // D1 = seglist BPTR
        words.push(move_imm_to_d(2)); // D2 = requested stack size
        words.push(0);
        words.push(8192);
        let child_cmdline_idx = words.len();
        words.push(move_imm_to_d(3)); // D3 = child's own paramptr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(4)); // D4 = paramlen
        words.push(0);
        words.push(CHILD_CMDLINE.len() as u16);
        push_jsr(&mut words, 6, -504); // RunCommand(a6)
        words.push(RTS);

        let extra_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let template_addr = extra_addr + template_offset;
        let array_addr = extra_addr + array_offset;
        let child_cmdline_addr = extra_addr + child_cmdline_offset;
        let name_addr = extra_addr + name_offset;
        patch_imm32(&mut words, parent_template_idx, template_addr);
        patch_imm32(&mut words, parent_array_idx, array_addr);
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, child_cmdline_idx, child_cmdline_addr);
        patch_imm32(&mut child_words, 0, template_addr);
        patch_imm32(&mut child_words, 3, array_addr);

        fs::write(tmp.path().join("child"), hunk_file_from_words(&child_words)).unwrap();

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: extra_addr + extra.len() as u32,
                args: vec!["PARENT_TOKEN".to_string()],
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(
            code, 0,
            "RunCommand should have run the child to completion"
        );

        let matched_ptr = rt.memory().read_u32(array_addr);
        assert_ne!(
            matched_ptr, 0,
            "the child's own ReadArgs call should have matched something"
        );
        assert_eq!(
            read_c_string(rt.memory(), matched_ptr),
            b"CHILD_TOKEN",
            "the child's ReadArgs should parse the child's own command line from its start, \
             not wherever the parent's prior ReadArgs call left DosState::input_pos"
        );
    }

    #[test]
    fn run_command_child_gets_its_own_pr_return_addr_frame() {
        // Issue #279, the RunCommand side: the command this handler
        // invokes gets the same entry frame real RunCommand builds --
        // stack size above the return address, pr_ReturnAddr pointing
        // at it, the child's initial sp one longword below -- and
        // pr_ReturnAddr is restored to the caller's afterwards. The
        // child here is vbcc `minres.o`'s idiom: stash a marker at
        // entry `sp - 4`, read it back at `pr_ReturnAddr - 8`, return
        // it. Before this, the child read the *parent's* frame and got
        // whatever happened to be 8 bytes under the main stack's top.
        let tmp = TempDir::new("e2e-runcommand-returnaddr");

        let mut child_words = vec![
            0x2F3C, 0x0000, 0x4C4C, // move.l #0x4C4C,-(sp)
            0x2C78, 0x0004, // movea.l (4).w,a6       ; ExecBase
            0x206E, 0x0114, // movea.l 276(a6),a0     ; ThisTask
            0x2068, 0x00B0, // movea.l 176(a0),a0     ; pr_ReturnAddr
            0x2028, 0xFFF8, // move.l -8(a0),d0       ; the stashed marker
            0x588F, // addq.l #4,sp
        ];
        child_words.push(RTS); // D0 = RunCommand's result

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = "SYS:child" (patched below)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg(a6): D0 = BPTR
        words.push(move_d0_to_d(1)); // D1 = seglist BPTR
        words.push(move_imm_to_d(2)); // D2 = requested stack size
        words.push(0);
        words.push(8192);
        words.push(move_imm_to_d(3)); // D3 = paramptr (none)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(4)); // D4 = paramlen
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -504); // RunCommand(a6): D0 = child's code
        words.push(RTS); // exit code = what the child recovered

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);
        let name = b"SYS:child\0";

        fs::write(tmp.path().join("child"), hunk_file_from_words(&child_words)).unwrap();

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for (i, &b) in name.iter().enumerate() {
            mem.write_u8(name_addr + i as u32, b);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: name_addr + name.len() as u32,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let main_task = rt.current_task();
        let caller_pr_return_addr = rt
            .memory()
            .read_u32(main_task + crate::exectask::PR_RETURNADDR_OFFSET);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x4C4C,
            "the invoked command should recover its own stashed block \
             through its own pr_ReturnAddr frame"
        );
        assert_eq!(
            rt.memory()
                .read_u32(main_task + crate::exectask::PR_RETURNADDR_OFFSET),
            caller_pr_return_addr,
            "RunCommand should restore the caller's pr_ReturnAddr"
        );
    }

    #[test]
    fn end_to_end_loadseg_returns_nonzero_bptr_then_unloadseg_succeeds() {
        let tmp = TempDir::new("e2e-loadseg");
        fs::write(tmp.path().join("prog"), tiny_single_hunk_file()).unwrap();
        let name = b"SYS:prog\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched below)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg(a6): D0 = BPTR or 0
        words.push(move_d0_to_d(1)); // D1 = seglist BPTR (survives to UnLoadSeg)
        push_jsr(&mut words, 6, -156); // UnLoadSeg(a6): D0 = DOSTRUE
        words.push(RTS); // exit code = UnLoadSeg's D0

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, DOSTRUE,
            "UnLoadSeg's D0 (DOSTRUE) should be the exit code"
        );
    }

    #[test]
    fn end_to_end_loadseg_missing_file_returns_zero_and_sets_ioerr() {
        let tmp = TempDir::new("e2e-loadseg-missing");
        let name = b"SYS:nope\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -150); // LoadSeg(a6): D0 = 0
        push_jsr(&mut words, 6, -132); // IoErr(a6): D0 = current IoErr()
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn end_to_end_find_segment_never_finds_anything() {
        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(2)); // D2 = 0 (no previous match)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(3)); // D3 = 0 (system flag)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -780); // FindSegment(a6): D0 = 0
        push_jsr(&mut words, 6, -132); // IoErr(a6): D0 = current IoErr()
        words.push(RTS);

        let name = b"anything\0";
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, None);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ERROR_OBJECT_NOT_FOUND);
    }

    // --- the built-in Run (issue #593) ---

    fn run_line(line: &str) -> Option<RunLine> {
        parse_run_line(line.as_bytes())
    }

    #[test]
    fn a_run_line_has_its_redirections_taken_off_and_a_command_left() {
        // The line the issue is about, as OpElim sends it.
        assert_eq!(
            run_line("Run >NIL: <NIL: OPELIM:Master"),
            Some(RunLine {
                input: Redirect::Nil,
                output: Redirect::Nil,
                command: b"OPELIM:Master".to_vec(),
            })
        );
        // Measured on Kickstart 3.1: any case, any order, arguments kept.
        for line in ["RUN <NIL: >NIL: x:p a b", "run x:p >NIL: a <NIL: b"] {
            let got = run_line(line).expect(line);
            assert_eq!((got.input, got.output), (Redirect::Nil, Redirect::Nil));
            assert!(got.command.starts_with(b"x:p"), "{line}");
        }
        assert_eq!(
            run_line("Run x:p hello world").unwrap().command,
            b"x:p hello world"
        );
        assert_eq!(run_line("Run x:p").unwrap().output, Redirect::Default);
    }

    #[test]
    fn run_redirections_can_be_files_appended_to_or_in_the_next_word() {
        let got = run_line("Run >> SYS:log <SYS:in prog").unwrap();
        assert_eq!(
            got.output,
            Redirect::File {
                name: "SYS:log".into(),
                append: true
            }
        );
        assert_eq!(
            got.input,
            Redirect::File {
                name: "SYS:in".into(),
                append: false
            }
        );
        assert_eq!(got.command, b"prog");
        let quoted = run_line("Run >\"SYS:my log\" \"SYS:my prog\" arg").unwrap();
        assert_eq!(
            quoted.output,
            Redirect::File {
                name: "SYS:my log".into(),
                append: false
            }
        );
        assert_eq!(quoted.command, b"\"SYS:my prog\" arg");
    }

    #[test]
    fn a_run_line_is_split_as_the_shell_does() {
        // A redirection starts wherever it is outside quotes, and `*"` in a
        // quoted word does not end it.
        let got = run_line("Run prog>SYS:log arg").unwrap();
        assert_eq!(got.command, b"prog arg");
        assert_eq!(
            got.output,
            Redirect::File {
                name: "SYS:log".into(),
                append: false
            }
        );
        let got = run_line("Run \"my prog\" \"a *\" b>c\" >NIL:").unwrap();
        assert_eq!(got.command, b"\"my prog\" \"a *\" b>c\"");
        assert_eq!(got.output, Redirect::Nil);
        // A tab is white space; a quoted `>` is not a redirection.
        let got = run_line("Run\tprog\t\"a>b\"").unwrap();
        assert_eq!(got.command, b"prog \"a>b\"");
        assert_eq!(got.output, Redirect::Default);
    }

    #[test]
    fn what_is_not_run_or_has_no_command_is_not_a_run_line() {
        assert_eq!(run_line("Runner x"), None);
        assert_eq!(run_line("echo Run x"), None);
        assert_eq!(run_line("Run"), None);
        assert_eq!(run_line("Run >NIL:"), None);
        assert_eq!(run_line("Run >"), None, "a redirection with no name");
        assert_eq!(run_line(""), None);
    }

    /// A caller that does `System(cmd)` (tags NULL), then `Delay(delay)`,
    /// and leaves System's result in `result_slot`; with a child program
    /// `SYS:child` that writes its arguments with `PutStr` and exits 7.
    fn run_through_system(cmd: &[u8], tmp: &TempDir, delay: u32) -> (Runtime<M68kCpu>, u32) {
        run_through_system_with_output(cmd, None, tmp, delay)
    }

    /// As [`run_through_system`], with `SYS_Output` a file the caller has
    /// opened (`MODE_NEWFILE`), if `sys_output` names one.
    fn run_through_system_with_output(
        cmd: &[u8],
        sys_output: Option<&[u8]>,
        tmp: &TempDir,
        delay: u32,
    ) -> (Runtime<M68kCpu>, u32) {
        let extra_addr = TRAP_TABLE_END + 0x300;
        let cmd_addr = extra_addr;
        let dos_name = extra_addr + 160;
        let result_slot = extra_addr + 200;
        let (tags, output_name) = (extra_addr + 208, extra_addr + 232);

        let mut child = vec![0x2408]; // move.l A0,D2
        child.extend_from_slice(&[0x2C78, 0x0004]); // movea.l 4.w,A6 (SysBase)
        child.extend_from_slice(&[0x227C, (dos_name >> 16) as u16, dos_name as u16]);
        child.push(0x7000); // moveq #0,D0
        push_jsr(&mut child, 6, -552); // OpenLibrary
        child.push(0x2C40); // movea.l D0,A6
        child.push(0x2202); // move.l D2,D1
        push_jsr(&mut child, 6, -948); // PutStr -> this process's Output()
        child.push(0x7007); // moveq #7,D0
        child.push(RTS);
        fs::write(tmp.path().join("child"), hunk_file_from_words(&child)).unwrap();

        let mut words = Vec::new();
        if sys_output.is_some() {
            load_d_imm(&mut words, 1, output_name);
            load_d_imm(&mut words, 2, 1006); // MODE_NEWFILE
            push_jsr(&mut words, 6, -30);
            store_d0_abs(&mut words, tags + 4); // SYS_Output's value
        }
        load_d_imm(&mut words, 1, cmd_addr);
        load_d_imm(&mut words, 2, if sys_output.is_some() { tags } else { 0 });
        push_jsr(&mut words, 6, -606); // SystemTagList(cmd, tags)
        store_d0_abs(&mut words, result_slot);
        load_d_imm(&mut words, 1, delay);
        push_jsr(&mut words, 6, -198); // Delay: the command runs
        words.push(0x7000);
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for (i, &b) in cmd.iter().chain(&[0u8]).enumerate() {
            mem.write_u8(cmd_addr + i as u32, b);
        }
        for (i, &b) in b"dos.library\0".iter().enumerate() {
            mem.write_u8(dos_name + i as u32, b);
        }
        if let Some(name) = sys_output {
            for (i, &b) in name.iter().chain(&[0u8]).enumerate() {
                mem.write_u8(output_name + i as u32, b);
            }
            let sys_output_tag: u32 = 0x8000_0000 + 32 + 2;
            mem.write_u32(tags, sys_output_tag);
            mem.write_u32(tags + 8, 0); // TAG_DONE
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                stack_size: 8192,
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        (rt, result_slot)
    }

    #[test]
    fn system_of_run_starts_the_command_in_the_background_and_returns_0() {
        // `Run >SYS:out <NIL: SYS:child hi there`: the command's output is
        // the file, its arguments are what follows it, and System is 0
        // though the command exits 7.
        let tmp = TempDir::new("run-builtin");
        let (rt, slot) = run_through_system(b"Run >SYS:out <NIL: SYS:child hi there", &tmp, 25);
        assert_eq!(rt.memory().read_u32(slot), 0, "System returns 0 for a Run");
        let written = fs::read(tmp.path().join("out")).expect("the command's output file");
        assert_eq!(written, b"hi there \n");
    }

    #[test]
    fn a_run_with_no_redirection_writes_where_system_was_told_to_write() {
        // Kickstart 3.1: `System("Run TEST:child", SYS_Output, file)` put
        // Run's `[CLI 3]` in the file, and the command's Output() was no
        // console. Here the command's output is that file.
        let tmp = TempDir::new("run-sysoutput");
        run_through_system_with_output(b"Run SYS:child via tag", Some(b"SYS:viatag"), &tmp, 25);
        let written = fs::read(tmp.path().join("viatag")).expect("the SYS_Output file");
        assert_eq!(written, b"via tag \n");
    }

    #[test]
    fn run_appends_to_a_file_that_is_not_there_yet() {
        let tmp = TempDir::new("run-append-new");
        run_through_system(b"Run >>SYS:fresh SYS:child new", &tmp, 25);
        assert_eq!(fs::read(tmp.path().join("fresh")).unwrap(), b"new \n");
    }

    #[test]
    fn run_appends_for_a_double_greater_than() {
        let tmp = TempDir::new("run-append");
        fs::write(tmp.path().join("out"), b"before\n").unwrap();
        run_through_system(b"run >>SYS:out SYS:child more", &tmp, 25);
        let written = fs::read(tmp.path().join("out")).unwrap();
        assert_eq!(written, b"before\nmore \n");
    }

    #[test]
    fn run_of_a_missing_command_is_still_0_and_an_unopenable_redirection_is_not() {
        // Kickstart 3.1: System("Run TEST:nosuch") was 0, the new process
        // reporting that it could not find the command.
        let tmp = TempDir::new("run-missing");
        let (rt, slot) = run_through_system(b"Run >NIL: SYS:nosuch", &tmp, 1);
        assert_eq!(rt.memory().read_u32(slot), 0);
        // A redirection the Shell cannot open fails the whole command.
        let tmp = TempDir::new("run-badredirect");
        let (rt, slot) = run_through_system(b"Run >SYS:nodir/out SYS:child", &tmp, 1);
        assert_eq!(rt.memory().read_u32(slot) as i32, -1);
    }

    // --- SystemTagList(SYS_Asynch): the command runs in-process (issue #264) ---

    /// `move.l D0,<abs32>`.
    fn store_d0_abs(words: &mut Vec<u16>, addr: u32) {
        words.extend_from_slice(&[0x23C0, (addr >> 16) as u16, addr as u16]);
    }

    /// `move.l <abs32>,Dn`.
    fn load_d_abs(words: &mut Vec<u16>, n: u16, addr: u32) {
        words.extend_from_slice(&[0x2039 | (n << 9), (addr >> 16) as u16, addr as u16]);
    }

    /// `move.l #imm32,Dn`.
    fn load_d_imm(words: &mut Vec<u16>, n: u16, value: u32) {
        words.extend_from_slice(&[move_imm_to_d(n), (value >> 16) as u16, value as u16]);
    }

    #[test]
    fn system_tag_list_asynch_runs_the_command_as_a_process_sharing_the_callers_pipe() {
        // What libnix's popen() does, minus libnix: open both ends of a
        // PIPE:, start a command asynchronously with the write end as
        // its output and an NP_ExitCode routine, then read the pipe.
        // The command is a second program in the *same* runtime (it has
        // to be: the pipe lives in this runtime's dos state), so its
        // PutStr has to reach the pipe -- its own Output(), not the
        // caller's -- and its exit has to close the write end (EOF for
        // the reader), report its return code to the NP_ExitCode
        // routine, and free what it loaded.
        const SYS_DUMMY: u32 = 0x8000_0000 + 32;
        const NP_DUMMY: u32 = 0x8000_0000 + 1000;
        let tmp = TempDir::new("asynch");

        let extra_addr = TRAP_TABLE_END + 0x300;
        let (pipe_name, nil_name, cmd) = (extra_addr, extra_addr + 16, extra_addr + 24);
        let tags = extra_addr + 48;
        let (rslot, hook_slot, n1_slot, n2_slot) = (
            extra_addr + 96,
            extra_addr + 100,
            extra_addr + 104,
            extra_addr + 108,
        );
        let buf = extra_addr + 112;
        let dos_name = extra_addr + 176;
        let sys_slot = extra_addr + 240;

        // The command: OpenLibrary("dos.library"), PutStr(its arguments),
        // exit code 7. A processes starts with nothing in A6.
        let mut child = vec![0x2408]; // move.l A0,D2
        child.extend_from_slice(&[0x2C78, 0x0004]); // movea.l 4.w,A6 (SysBase)
        child.extend_from_slice(&[0x227C, (dos_name >> 16) as u16, dos_name as u16]);
        child.push(0x7000); // moveq #0,D0
        push_jsr(&mut child, 6, -552); // OpenLibrary
        child.push(0x2C40); // movea.l D0,A6
        child.push(0x2202); // move.l D2,D1
        push_jsr(&mut child, 6, -948); // PutStr -> this process's Output()
        child.push(0x7007); // moveq #7,D0
        child.push(RTS);
        fs::write(tmp.path().join("child"), hunk_file_from_words(&child)).unwrap();

        // The caller (A6 = dos.library at start).
        let mut words = Vec::new();
        load_d_imm(&mut words, 1, pipe_name);
        load_d_imm(&mut words, 2, 1006); // MODE_NEWFILE: the write end
        push_jsr(&mut words, 6, -30);
        store_d0_abs(&mut words, tags + 8 + 4); // SYS_Output's value
        load_d_imm(&mut words, 1, pipe_name);
        load_d_imm(&mut words, 2, 1005); // MODE_OLDFILE: the read end
        push_jsr(&mut words, 6, -30);
        store_d0_abs(&mut words, rslot);
        load_d_imm(&mut words, 1, nil_name);
        load_d_imm(&mut words, 2, 1005);
        push_jsr(&mut words, 6, -30);
        store_d0_abs(&mut words, tags + 4); // SYS_Input's value
        load_d_imm(&mut words, 1, cmd);
        load_d_imm(&mut words, 2, tags);
        push_jsr(&mut words, 6, -606); // SystemTagList(cmd, tags)
        store_d0_abs(&mut words, sys_slot);
        for slot in [n1_slot, n2_slot] {
            load_d_abs(&mut words, 1, rslot);
            load_d_imm(&mut words, 2, buf);
            load_d_imm(&mut words, 3, 63);
            push_jsr(&mut words, 6, -42); // Read: blocks until the command writes / exits
            store_d0_abs(&mut words, slot);
        }
        words.push(0x7000); // moveq #0,D0
        words.push(RTS);
        // NP_ExitCode routine: D0 = return code, D1 = NP_ExitData (a slot).
        let hook = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.extend_from_slice(&[0x2041, 0x2080, RTS]); // movea.l D1,A0 ; move.l D0,(A0) ; rts

        let mut extra = vec![0u8; 256];
        let mut put = |at: u32, bytes: &[u8]| {
            let o = (at - extra_addr) as usize;
            extra[o..o + bytes.len()].copy_from_slice(bytes);
        };
        put(pipe_name, b"PIPE:sys\0");
        put(nil_name, b"NIL:\0");
        put(cmd, b"\"SYS:child\" hi there\0");
        put(dos_name, b"dos.library\0");
        for (i, (id, value)) in [
            (SYS_DUMMY + 1, 0), // SYS_Input: patched at run time
            (SYS_DUMMY + 2, 0), // SYS_Output: patched at run time
            (SYS_DUMMY + 3, 1), // SYS_Asynch
            (NP_DUMMY + 24, hook),
            (NP_DUMMY + 25, hook_slot),
            (0, 0), // TAG_DONE
        ]
        .into_iter()
        .enumerate()
        {
            put(tags + i as u32 * 8, &id.to_be_bytes());
            put(tags + i as u32 * 8 + 4, &value.to_be_bytes());
        }

        // A small stack: the command gets one of the caller's size, and
        // this test's memory is only 128 KiB.
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                stack_size: 8192,
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        let result = rt.run(&mut out, None);
        assert_eq!(
            rt.memory().read_u32(sys_slot),
            0,
            "SystemTagList(SYS_Asynch) reports 0 once the command has started (run: {result:?})"
        );
        result.expect("run should succeed");

        let mem = rt.memory();
        assert_eq!(
            mem.read_u32(n1_slot),
            10,
            "the command's PutStr must have reached the pipe, via its own Output()"
        );
        let got: Vec<u8> = (0..10).map(|i| mem.read_u8(buf + i)).collect();
        assert_eq!(got, b"hi there \n");
        assert_eq!(
            mem.read_u32(n2_slot),
            0,
            "the command's exit must close its end of the pipe: EOF"
        );
        assert_eq!(
            mem.read_u32(hook_slot),
            7,
            "NP_ExitCode's routine must get the command's return code, and NP_ExitData"
        );
        assert!(
            out.is_empty(),
            "the command's output belongs to the pipe, not the caller's stdout: {out:?}"
        );
    }

    #[test]
    fn system_tag_list_asynch_fails_cleanly_for_a_command_that_does_not_exist() {
        // -1 and IoErr(), with nothing left half-started; the caller
        // still owns the handles it passed in.
        const SYS_ASYNCH: u32 = 0x8000_0000 + 32 + 3;
        let tmp = TempDir::new("asynch-missing");
        let extra_addr = TRAP_TABLE_END + 0x300;
        let (cmd, tags) = (extra_addr, extra_addr + 16);

        let mut words = Vec::new();
        load_d_imm(&mut words, 1, cmd);
        load_d_imm(&mut words, 2, tags);
        push_jsr(&mut words, 6, -606); // SystemTagList
        words.push(RTS); // exit code = D0

        let mut extra = vec![0u8; 64];
        extra[..12].copy_from_slice(b"SYS:nothere\0");
        extra[16..20].copy_from_slice(&SYS_ASYNCH.to_be_bytes());
        extra[20..24].copy_from_slice(&1u32.to_be_bytes());

        let mut rt = runtime_with_program_and_extra(&words, extra_addr, &extra, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1);
    }
    // --- hunk memory flags (issue #332) ---

    /// A file of one-longword `HUNK_DATA` hunks whose size-table words
    /// carry `flags` (one per hunk).
    fn file_with_hunk_flags(flags: &[u32]) -> Vec<u8> {
        let mut buf: Vec<u8> = Vec::new();
        let mut push = |v: u32| buf.extend_from_slice(&v.to_be_bytes());
        push(0x3F3); // HUNK_HEADER
        push(0);
        push(flags.len() as u32);
        push(0);
        push(flags.len() as u32 - 1);
        for f in flags {
            push(f | 1);
        }
        for _ in flags {
            push(0x3EA); // HUNK_DATA
            push(1);
            push(0xCAFE_F00D);
            push(0x3F2); // HUNK_END
        }
        buf
    }

    fn layout_heap() -> (GuestHeap, FlatMemory) {
        use crate::memmap::{MemoryLayout, MemoryRegion, RegionKind};
        // Chip 2 MiB + 1 MiB of CPU-board RAM: MEMF_ANY prefers the latter.
        let layout = MemoryLayout::new(vec![
            MemoryRegion::new(RegionKind::Chip, 0, 0x20_0000),
            MemoryRegion::new(RegionKind::Accelerator, 0x0800_0000, 0x10_0000),
        ])
        .unwrap();
        (
            GuestHeap::with_layout(layout.clone(), 0x4000, u32::MAX),
            FlatMemory::from_layout(&layout),
        )
    }

    /// Real `LoadSeg` allocates each hunk with the memory kind its flags
    /// ask for: `HUNKF_CHIP` data must be chip RAM (a program that checks
    /// `TypeOfMem` for DMA-able buffers sees what it would on hardware),
    /// `HUNKF_FAST` and unflagged hunks take the preferred (fast) RAM.
    #[test]
    fn each_hunk_lands_in_the_memory_its_flags_ask_for() {
        const CHIP: u32 = 0x4000_0000;
        const FAST: u32 = 0x8000_0000;
        let file = loader::parse(&file_with_hunk_flags(&[0, CHIP, FAST])).unwrap();
        let (mut heap, mut mem) = layout_heap();
        let seglist = build_seglist(&file, &mut heap, &mut mem).unwrap();
        let attrs: Vec<u32> = seglist
            .alloc_addrs
            .iter()
            .map(|&a| heap.attributes_at(a).unwrap())
            .collect();
        // CPU-board RAM (any/fast) is 0x505; chip is 0x703.
        assert_eq!(attrs, [0x505, 0x703, 0x505]);
    }

    /// The shared hunk allocator (used by `LoadSeg` and by overlay nodes)
    /// applies the flags and the fast-hunk fallback itself.
    #[test]
    fn alloc_hunk_applies_the_flags_and_the_fast_fallback() {
        use loader::HunkMemory;
        let (mut heap, mut mem) = layout_heap();
        let kinds = [
            (HunkMemory::Any, 0x505),
            (HunkMemory::Chip, 0x703),
            (HunkMemory::Fast, 0x505),
            (HunkMemory::Attributes(crate::execmem::MEMF_CHIP), 0x703),
        ];
        for (memory, want) in kinds {
            let a = alloc_hunk(&mut heap, &mut mem, 64, memory).unwrap();
            assert_eq!(heap.attributes_at(a), Some(want), "{memory:?}");
        }
        // No fast RAM: "prefers fast" falls back, "must be fast" fails.
        use crate::memmap::{MemoryLayout, MemoryRegion, RegionKind};
        let chip_only =
            MemoryLayout::new(vec![MemoryRegion::new(RegionKind::Chip, 0, 0x20_0000)]).unwrap();
        let mut heap = GuestHeap::with_layout(chip_only.clone(), 0x4000, u32::MAX);
        let mut mem = FlatMemory::from_layout(&chip_only);
        assert!(alloc_hunk(&mut heap, &mut mem, 64, HunkMemory::Fast).is_ok());
        assert!(
            alloc_hunk(
                &mut heap,
                &mut mem,
                64,
                HunkMemory::Attributes(crate::execmem::MEMF_FAST)
            )
            .is_err()
        );
    }

    /// The extended form names the `MEMF_*` attributes outright.
    #[test]
    fn an_extended_hunk_flag_is_allocated_with_its_memf_attributes() {
        let mut buf = file_with_hunk_flags(&[0xC000_0000]);
        // Splice MEMF_CHIP|MEMF_CLEAR after the body's HUNK_DATA type word
        // (and mark it as the extended form).
        let at = buf
            .windows(4)
            .position(|w| w == 0x3EAu32.to_be_bytes())
            .unwrap();
        buf[at..at + 4].copy_from_slice(&(0xC000_0000u32 | 0x3EA).to_be_bytes());
        buf.splice(at + 4..at + 4, (0x2u32 | 0x1_0000).to_be_bytes());
        let file = loader::parse(&buf).unwrap();
        let (mut heap, mut mem) = layout_heap();
        let seglist = build_seglist(&file, &mut heap, &mut mem).unwrap();
        assert_eq!(heap.attributes_at(seglist.alloc_addrs[0]), Some(0x703));
    }

    /// A fast hunk only *prefers* fast RAM: on a chip-only machine it
    /// loads into chip, where a chip hunk with no chip RAM left fails the
    /// whole load and leaks nothing.
    #[test]
    fn a_fast_hunk_falls_back_but_a_chip_hunk_does_not() {
        use crate::memmap::{MemoryLayout, MemoryRegion, RegionKind};
        const CHIP: u32 = 0x4000_0000;
        const FAST: u32 = 0x8000_0000;
        let chip_only =
            MemoryLayout::new(vec![MemoryRegion::new(RegionKind::Chip, 0, 0x20_0000)]).unwrap();
        let mut heap = GuestHeap::with_layout(chip_only.clone(), 0x4000, u32::MAX);
        let mut mem = FlatMemory::from_layout(&chip_only);
        let file = loader::parse(&file_with_hunk_flags(&[FAST])).unwrap();
        let seglist = build_seglist(&file, &mut heap, &mut mem).unwrap();
        assert_eq!(heap.attributes_at(seglist.alloc_addrs[0]), Some(0x703));

        // A chip hunk too big for what chip RAM has left fails, and the
        // segments allocated before it are freed again.
        let free_before = heap.free_bytes();
        let mut big = file_with_hunk_flags(&[0, CHIP]);
        // Make the second hunk's table size 4 MiB (flags kept).
        let size_at = 5 * 4 + 4; // header longs, then the first table entry
        big[size_at..size_at + 4].copy_from_slice(&(CHIP | 0x10_0000).to_be_bytes());
        let file = loader::parse(&big).unwrap();
        assert!(build_seglist(&file, &mut heap, &mut mem).is_err());
        assert_eq!(
            heap.free_bytes(),
            free_before,
            "a failed LoadSeg leaks nothing"
        );
    }

    fn plain_hunk(kind: loader::HunkKind, data: Vec<u8>, size: usize) -> loader::Hunk {
        loader::Hunk {
            kind,
            data,
            reserved_size: size,
            memory: loader::HunkMemory::Any,
            relocs: Vec::new(),
            debug_blocks: Vec::new(),
            symbol_blocks: Vec::new(),
        }
    }

    #[test]
    fn build_seglist_applies_a_pc_relative_reloc_as_a_displacement_360() {
        // HUNK_RELRELOC32 patches the displacement from the patch site to
        // the target, not the target's absolute address.
        let mut code = plain_hunk(loader::HunkKind::Code, vec![0; 8], 8);
        code.relocs.push(loader::Reloc32 {
            offset: 0,
            target_hunk: 1,
            kind: loader::RelocKind::PcRelative,
        });
        code.relocs.push(loader::Reloc32 {
            offset: 4,
            target_hunk: 1,
            kind: loader::RelocKind::Absolute,
        });
        let file = HunkFile {
            hunks: vec![code, plain_hunk(loader::HunkKind::Bss, Vec::new(), 8)],
            overlay: None,
        };
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);

        let seglist = build_seglist(&file, &mut heap, &mut mem).unwrap();
        let payload0 = seglist.alloc_addrs[0] + SEG_HEADER_SIZE;
        let payload1 = seglist.alloc_addrs[1] + SEG_HEADER_SIZE;
        assert_eq!(mem.read_u32(payload0), payload1.wrapping_sub(payload0));
        assert_eq!(mem.read_u32(payload0 + 4), payload1);
    }

    fn overlay_root_file(hunk0: Vec<u8>, total_hunks: usize) -> HunkFile {
        let size = hunk0.len();
        HunkFile {
            hunks: vec![plain_hunk(loader::HunkKind::Code, hunk0, size)],
            overlay: Some(loader::OverlayInfo {
                table: loader::OverlayTable { raw: Vec::new() },
                total_hunks,
            }),
        }
    }

    fn overlay_hunk0(magic: u32) -> Vec<u8> {
        let mut v = vec![0u8; 0x18];
        v[4..8].copy_from_slice(&magic.to_be_bytes());
        v
    }

    #[test]
    fn overlay_root_with_a_bad_header_is_refused_without_writing_360() {
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        for hunk0 in [overlay_hunk0(0x1234), vec![0u8; 8]] {
            let file = overlay_root_file(hunk0, 2);
            let overlay = file.overlay.as_ref().unwrap();
            let err = build_overlay_root_seglist(
                &file,
                overlay,
                0,
                OverlaySource::Host(PathBuf::new()),
                &mut heap,
                &mut mem,
            )
            .unwrap_err();
            assert!(matches!(err, OverlayRootError::BadHeader), "{err:?}");
        }
    }

    #[test]
    fn overlay_root_with_an_absurd_table_size_fails_cleanly_360() {
        // table_size 0x40000001 made `total_hunks as u32 * 4` wrap to 4
        // (a 4-byte allocation) while the loops walked a billion hunks.
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let file = overlay_root_file(overlay_hunk0(overlay_header::MAGIC_VALUE), 0x4000_0001);
        let overlay = file.overlay.as_ref().unwrap();
        let err = build_overlay_root_seglist(
            &file,
            overlay,
            0,
            OverlaySource::Host(PathBuf::new()),
            &mut heap,
            &mut mem,
        )
        .unwrap_err();
        assert!(matches!(err, OverlayRootError::Heap), "{err:?}");
    }

    #[test]
    fn a_failed_node_reload_restores_the_resident_payload_addresses_360() {
        // Slots 1-2 hold a resident node; a failed reload had overwritten
        // them with blocks it then freed. Restoring (not clearing) keeps
        // later nodes' relocations against the resident node valid.
        let mut slots = vec![Some(0x100), Some(0x200), Some(0x300), None];
        let saved = [Some(0x200), Some(0x300)];
        slots[1] = Some(0xDEAD);
        slots[2] = Some(0xBEEF);
        restore_node_payloads(&mut slots, 1, &saved);
        assert_eq!(slots, vec![Some(0x100), Some(0x200), Some(0x300), None]);
    }

    /// A `LoadSeg`ed overlay root with its one node file offset: returns
    /// `(heap, mem, dos, root_bptr, segments_bptr, fh_bptr, node_offset)`.
    #[allow(clippy::type_complexity)]
    fn loaded_overlay_root(
        tmp: &TempDir,
    ) -> (GuestHeap, FlatMemory, DosState, u32, u32, u32, usize) {
        let (bytes, node_offset) = overlay_root_and_one_node_file();
        fs::write(tmp.path().join("prog"), &bytes).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let root_bptr = dos.load_seg(&mut heap, &mut mem, "SYS:prog").unwrap();
        let hunk0_payload = dos.seglists[&root_bptr][0] + SEG_HEADER_SIZE;
        let fh_bptr = mem.read_u32(hunk0_payload + 8);
        let segments_bptr = mem.read_u32(hunk0_payload + 0x10);
        (
            heap,
            mem,
            dos,
            root_bptr,
            segments_bptr,
            fh_bptr,
            node_offset,
        )
    }

    fn load_node(
        heap: &mut GuestHeap,
        mem: &mut FlatMemory,
        dos: &mut DosState,
        segments_bptr: u32,
        fh_bptr: u32,
        node_offset: usize,
    ) -> u32 {
        dos.seek(
            addr_from_bptr(fh_bptr),
            node_offset as i32,
            OFFSET_BEGINNING,
        )
        .unwrap();
        dos.load_overlay_node(heap, mem, segments_bptr, fh_bptr)
            .unwrap()
    }

    #[test]
    fn a_displaced_overlay_node_can_be_unloaded_and_loaded_again_360() {
        // The manager UnLoadSegs a node when a sibling displaces it; that
        // used to abort the run ("isn't a live seglist").
        let tmp = TempDir::new("overlay-node-unload");
        let (mut heap, mut mem, mut dos, _root, segments_bptr, fh_bptr, node_offset) =
            loaded_overlay_root(&tmp);

        let node = load_node(
            &mut heap,
            &mut mem,
            &mut dos,
            segments_bptr,
            fh_bptr,
            node_offset,
        );
        assert!(dos.seglists.contains_key(&node), "the node is a seglist");
        assert!(dos.overlay_roots[&segments_bptr].payload_addrs[1].is_some());
        let slot = addr_from_bptr(segments_bptr) + 4;
        assert_eq!(mem.read_u32(slot), node, "oh_Segments[1] names the node");

        dos.unload_seg(&mut heap, &mut mem, node)
            .expect("the node unloads");
        assert!(!dos.seglists.contains_key(&node));
        assert!(
            dos.overlay_roots[&segments_bptr].payload_addrs[1].is_none(),
            "its hunk is no longer a relocation target"
        );
        assert_eq!(
            mem.read_u32(slot),
            0,
            "and oh_Segments[1] no longer names it"
        );
        assert!(
            dos.unload_seg(&mut heap, &mut mem, node).is_err(),
            "no double unload"
        );

        // ... and the node can be loaded again.
        let again = load_node(
            &mut heap,
            &mut mem,
            &mut dos,
            segments_bptr,
            fh_bptr,
            node_offset,
        );
        assert!(dos.seglists.contains_key(&again));
    }

    #[test]
    fn unloading_an_overlay_root_frees_everything_it_owns_360() {
        // Real UnLoadSeg on an overlay root (the 0xABCD magic) also frees
        // the loaded nodes, the oh_Segments array and oh_OVTab, and closes
        // oh_FileHandle: no heap block is left behind. (The one block that
        // stays is the lazily created filesystem packet port every handle
        // shares, which lives for the whole run.)
        let tmp = TempDir::new("overlay-root-unload");
        let (mut heap, mut mem, mut dos, root, segments_bptr, fh_bptr, node_offset) =
            loaded_overlay_root(&tmp);
        let node = load_node(
            &mut heap,
            &mut mem,
            &mut dos,
            segments_bptr,
            fh_bptr,
            node_offset,
        );
        let mut owned: Vec<u32> = vec![addr_from_bptr(fh_bptr)];
        owned.push(dos.overlay_roots[&segments_bptr].segments_array_addr);
        owned.push(dos.overlay_roots[&segments_bptr].ovtab_addr);
        owned.extend(dos.seglists[&root].clone());
        owned.extend(dos.seglists[&node].clone());

        dos.unload_seg(&mut heap, &mut mem, root)
            .expect("the root unloads");

        assert!(dos.seglists.is_empty(), "root and node seglists gone");
        assert!(dos.overlay_roots.is_empty());
        assert!(dos.overlay_nodes.is_empty());
        assert!(dos.overlay_root_tables.is_empty());
        assert!(
            !dos.handles.contains_key(&addr_from_bptr(fh_bptr)),
            "oh_FileHandle was closed"
        );
        for addr in owned {
            assert!(heap.size_of_live_alloc(addr).is_none(), "{addr:#x} leaked");
        }
        let port = dos.fs_port_addr(&mut heap, &mut mem).unwrap();
        assert!(heap.size_of_live_alloc(port).is_some());
        assert_eq!(
            heap.live_alloc_count(),
            1,
            "only the shared filesystem port remains"
        );
    }
}
