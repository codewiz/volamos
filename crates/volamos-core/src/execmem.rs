//! `exec.library` memory allocation: `AllocMem`/`FreeMem`/`AllocVec`/
//! `FreeVec`/`AvailMem` (T16, Phase 3 stage 2), plus `CopyMem`/
//! `CopyMemQuick` (a raw memory-copy pair, not an allocator, but too
//! small to earn its own module -- added here since it's still squarely
//! an "exec.library memory-related call"), plus `CacheControl` (same
//! reasoning: not an allocator, but a small, memory-system-adjacent
//! call with no better home -- see [`cache_control_handler`]), plus
//! `CreatePool`/`DeletePool`/`AllocPooled`/`FreePooled` (a thin layer
//! over the same flat [`GuestHeap`] the other allocators use -- see
//! [`create_pool_handler`]).
//!
//! # Design: one allocator over typed regions, no `MemHeader`/`MemChunk` emulation
//!
//! Since issue #332 the one [`crate::guestmem::GuestHeap`] is built over a
//! [`crate::memmap::MemoryLayout`]: its free blocks belong to chip, slow,
//! Zorro or CPU-board *regions*, and the memory-kind bits of an
//! `AllocMem` requirement pick among them like real exec picks a
//! `MemHeader` (see the `MEMF_*` notes below). That is still a single
//! arena shared with the runtime's own host-side allocations; what the
//! guest sees of that arena is a real `MemHeader` per region in
//! `ExecBase.MemList`, with a `MemChunk` chain over its free blocks,
//! kept up to date at `Forbid`/`Disable` (issue #318, see
//! [`crate::guestmem::GuestHeap::sync_memlist`]).
//!
//! Per `docs/plan.md`'s Phase 3 scope ("start flat, add `MemHeader`
//! emulation only when a corpus binary trips on it"), this module does
//! *not* build any guest-visible `MemHeader`/`MemChunk` chain -- there is
//! no fake `struct MemHeader` a guest program could walk (a program that
//! inspects that structure directly, rather than going through the
//! documented `AllocMem`/`FreeMem` API, is the known, accepted edge case
//! that flat mode doesn't support). Instead, [`crate::guestmem::GuestHeap`]
//! -- the *same* free-list allocator T8's `dosfile.rs`/`doslock.rs`
//! handlers already carve `FileHandle`/`FileInfoBlock`/lock structures
//! out of -- becomes the allocator behind these calls too. That means a
//! guest's `AllocMem`'d block and this runtime's own host-side guest
//! allocations (file handles, fake-library jump tables, ...) share one
//! arena; that's fine and intended, exactly as the plan calls for ("the
//! exec calls become the guest-visible interface to that SAME heap").
//!
//! # Size rounding and alignment: `AllocMem` is 8-aligned, `GuestHeap` is 4
//!
//! Real `AllocMem` rounds the requested size up to a multiple of `MEMBLOCKSIZE`
//! (8 bytes on all real AmigaOS memory pools) before allocating, and every
//! block it returns sits on an 8-byte boundary (`Allocate`'s autodoc: "All
//! blocks, whether free or allocated, will be block aligned"; `MEM_BLOCKSIZE`
//! is 8 in `<exec/memory.h>`). This runtime's `GuestHeap` only guarantees
//! 4-byte alignment by default (T8's own requirement -- see `guestmem.rs`).
//! Rather than changing that for every other handler in the runtime, where
//! 4-byte alignment is sufficient and 8 would waste space for no benefit,
//! the exec handlers ask for it per allocation: [`round_up_8`] rounds the
//! *size* here, at the call boundary, and
//! [`crate::guestmem::GuestHeap::alloc_aligned_for`] places the *address* on
//! an 8-byte boundary (`AllocMem`, `AllocEntry`, `AllocPooled`, the pool
//! header). Without that a block's address mod 8 depended on how large the
//! loaded program happened to be -- so any code with an alignment-dependent
//! path (OpenSSL's `sha512.c` copies unaligned input) changed speed when
//! unrelated code grew or shrank (issue #355). Since 8 is a multiple of 4,
//! the value `GuestHeap` records as the live allocation's size (see
//! [`crate::guestmem::GuestHeap::size_of_live_alloc`]) is exactly the
//! 8-rounded value, which is what lets `FreeMem`'s size-mismatch check
//! (below) compare directly against `GuestHeap`'s own bookkeeping instead of
//! needing a parallel host-side size map.
//!
//! # `FreeMem`: loud failure on a wrong size
//!
//! Real `FreeMem` trusts the caller's `byteSize` argument completely --
//! passing the wrong size corrupts the free list silently. This runtime
//! is a bug-catching tool first, so instead: [`GuestHeap::
//! size_of_live_alloc`] gives the *actual* recorded size of the block at
//! that address, and `FreeMem` compares the (8-rounded) `byteSize`
//! argument against it, failing loudly with [`DispatchError::HandlerFailed`]
//! on any mismatch (wrong size, or an address `GuestHeap` doesn't know as
//! a live allocation at all -- covers both "never allocated here" and
//! "already freed"/double-free).
//!
//! # `NULL` handling
//!
//! - `FreeMem(NULL, size)`: real AmigaOS's own Autodocs are explicit that
//!   `memoryBlock` may be `NULL`, in which case `FreeMem` does nothing
//!   (this is *not* the same as `FreeVec`'s NULL tolerance being a
//!   post-hoc convention -- `FreeMem`'s NULL-is-a-no-op is documented
//!   ROM behavior on every AmigaOS version this project targets). Treated
//!   as a no-op here regardless of `byteSize`, matching vamos.
//! - `FreeVec(NULL)`: also a documented, legal no-op on real `FreeVec`
//!   (unlike bare `FreeMem`, `FreeVec` predates any version-gating
//!   concern here -- it's always been NULL-safe). Treated as a no-op.
//! - `AllocMem(0, ...)` / `AllocVec(0, ...)`: real `AllocMem` handles a
//!   zero-byte request by simply not allocating anything useful; to keep
//!   this runtime's `GuestHeap` bookkeeping simple (no zero-sized live
//!   allocations that `FreeMem`/`FreeVec` would then have to special-case
//!   the size-rounding of), a `byteSize` of 0 returns `0` (`NULL`)
//!   directly without touching the heap at all -- indistinguishable from
//!   real `AllocMem`'s "out of memory" failure mode from the guest's
//!   point of view, which is fine: a well-behaved caller checks for NULL
//!   either way.
//!
//! # `AllocVec`/`FreeVec`: the classic "+4 header" scheme
//!
//! Real `AllocVec` allocates `byteSize + sizeof(ULONG)` bytes, stores the
//! requested size plus 4 (`byteSize + 4`, *not* rounded up -- measured on
//! real Kickstart 3.1) in the leading `ULONG`, and returns a pointer
//! just past it -- so a guest can read the size back from
//! `returned_ptr[-1]` (the block itself is that, rounded up to 8). This module follows
//! that scheme exactly: the block is `AllocMem`-aligned (8 bytes, above),
//! the header is the 4-byte `byteSize + 4` at `block[0..4]`, and `AllocVec` returns
//! `block + 4`, so the result is always 4 mod 8 as on exec. (An earlier
//! version used an 8-byte header to keep the result 8-aligned on a heap that
//! was itself only 4-aligned; that gave neither exec's addresses nor stable
//! ones -- issue #355.) The block is rounded to 8 as a whole, so the guest
//! gets up to 4 spare bytes past `byteSize`.
//!
//! Unlike real `FreeVec` (which *reads* the size back out of guest memory
//! at `ptr[-1]`), this module's `FreeVec` never reads guest memory at
//! all: since the header size is a fixed constant, the block's start
//! address is recovered by pure arithmetic (`user_ptr - ALLOCVEC_HEADER_SIZE`),
//! and [`crate::guestmem::GuestHeap::size_of_live_alloc`] is consulted
//! (keyed by that derived block address) purely as a validity check --
//! not because we need it to know how much to free (`GuestHeap::free`
//! already knows that). This sidesteps adding any new host-side
//! parallel map: `GuestHeap`'s own live-allocation bookkeeping is the
//! single source of truth, exactly as it already is for `FreeMem` above.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{
    CACHE_BITS_ADDR, DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable,
};
use crate::lvos::exec::EXEC_LVOS;
use crate::memory::AddressSpace;
use crate::sanitize::PoisonReason;

// --- MEMF_* flags (a subset of the real `<exec/memory.h>` bits). Since
// issue #332 the *kind-of-memory* bits (PUBLIC, CHIP, FAST, LOCAL,
// 24BITDMA) are honoured: guest RAM is a set of regions, each with the
// attribute word of the real `MemHeader` it models, and an allocation
// only comes from a region whose attributes include every requested bit
// (see `PLACEMENT_BITS` and `GuestHeap::alloc_for`). The behaviour bits
// that change what a call does -- MEMF_CLEAR, and the AvailMem-only
// MEMF_LARGEST/MEMF_TOTAL -- are handled here; MEMF_REVERSE and
// MEMF_NO_EXPUNGE are still accepted and ignored. ---

/// Requests memory from public RAM. Every region is public, so this
/// never excludes one, but it is part of the kind-of-memory match.
pub const MEMF_PUBLIC: u32 = 1 << 0;
/// Requests chip RAM: only the chip region satisfies it, and
/// `MEMF_CHIP | MEMF_FAST` (no such memory) fails like real exec.
pub const MEMF_CHIP: u32 = 1 << 1;
/// Requests fast RAM: any non-chip region (slow, Zorro II/III,
/// CPU-board RAM). With no such region the allocation fails.
pub const MEMF_FAST: u32 = 1 << 2;
/// Requests memory that survives a reset: chip RAM, slow RAM and
/// CPU-board RAM have it, Zorro II/III expansion RAM does not
/// (measured on Kickstart 3.1).
pub const MEMF_LOCAL: u32 = 1 << 8;
/// Requests memory a 24-bit DMA device can reach: regions wholly below
/// 16 MiB.
pub const MEMF_24BITDMA: u32 = 1 << 9;
/// Requests the returned block be zeroed before use. Honoured by
/// `AllocMem`/`AllocVec`/`AllocPooled`.
pub const MEMF_CLEAR: u32 = 1 << 16;
/// `AvailMem`-only: report the size of the single largest free block
/// instead of the sum of all free bytes. Wins over [`MEMF_TOTAL`] when
/// both are given, as on real Kickstart 3.1.
pub const MEMF_LARGEST: u32 = 1 << 17;
/// Requests the allocator search the free list from the opposite end
/// (used historically to reduce fragmentation between chip/fast pools).
/// Accepted and ignored.
pub const MEMF_REVERSE: u32 = 1 << 18;
/// `AvailMem`-only: the whole size of the matching regions, free or not
/// (an 8 MiB Zorro II board reports 8388608), instead of the free
/// bytes. Needs a memory layout; a bare heap without one answers with
/// the plain free-bytes query.
pub const MEMF_TOTAL: u32 = 1 << 19;
/// "Do not expunge libraries to satisfy this request." No library is
/// ever expunged by an allocation here; accepted and ignored.
pub const MEMF_NO_EXPUNGE: u32 = 1 << 31;

/// The `MEMF_*` bits of an `AllocMem`/`AvailMem` requirement that name a
/// *kind of memory* -- the ones a `MemHeader`'s `mh_Attributes` is
/// matched against -- as opposed to behaviour flags (`MEMF_CLEAR`,
/// `MEMF_LARGEST`, ...). Real exec skips every header that lacks any of
/// them. [`crate::memmap::MEMF_KICK`] is in the set although no handler
/// here ever passes it; it is matched like the rest.
const PLACEMENT_BITS: u32 =
    MEMF_PUBLIC | MEMF_CHIP | MEMF_FAST | MEMF_LOCAL | MEMF_24BITDMA | crate::memmap::MEMF_KICK;

/// The part of `requirements` that selects a memory region.
pub(crate) fn placement(requirements: u32) -> u32 {
    requirements & PLACEMENT_BITS
}

/// Size in bytes rounded to on every `AllocMem`/`FreeMem` request, and
/// used as the `AllocVec`/`FreeVec` header size -- see the module docs.
pub(crate) const MEMBLOCKSIZE: u32 = 8;

/// Rounds `value` up to the nearest multiple of [`MEMBLOCKSIZE`] (8),
/// matching real `AllocMem`'s own size rounding. Saturates rather than
/// wrapping on overflow, mirroring [`crate::guestmem`]'s `align_up`.
fn round_up_8(value: u32) -> u32 {
    value
        .checked_add(MEMBLOCKSIZE - 1)
        .map_or(!(MEMBLOCKSIZE - 1), |v| v & !(MEMBLOCKSIZE - 1))
}

/// `AllocVec`'s header size (one `ULONG`) -- see the module docs'
/// "`AllocVec`/`FreeVec`" section.
const ALLOCVEC_HEADER_SIZE: u32 = 4;

/// Fills a freshly-allocated block's user range with the
/// `--dirty-heap` poison pattern, if one is configured on the heap
/// (issue #80). A no-op otherwise.
///
/// Real `AllocMem` without `MEMF_CLEAR` returns whatever debris was in
/// that memory. volamos's guest memory starts zeroed, so an uncleared
/// allocation reads as zeros and a guest that relies on that takes the
/// lucky path every time -- masking a bug that fails sporadically on
/// real hardware. This makes the debris real.
///
/// **Call this at exactly the same point the `MEMF_CLEAR` zeroing
/// happens, i.e. before `poison_allocation_edges`.** The ordering is
/// what makes `--dirty-heap` and `--sanitize-uninit` compose instead of
/// cancelling out: these writes go through the checked path and so heal
/// their shadow bytes to valid, and `poison_allocation_edges` then
/// re-marks the user range uninitialized afterwards. Filling *after*
/// the poison step would instead mark every byte initialized and
/// silence uninitialized-read reporting entirely.
fn apply_dirty_fill<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32, len: u32) {
    let Some(byte) = ctx.heap.dirty_fill() else {
        return;
    };
    for i in 0..len {
        ctx.mem.write_u8(addr.wrapping_add(i), byte);
    }
}

/// Poisons the sanitizer shadow map around a freshly-created allocation
/// at `addr` (issue #65). A no-op unless both a shadow map is installed
/// (`--sanitize`) and the allocation actually exists in the heap.
///
/// `pub(crate)` because `AllocMem`/`AllocVec`/`AllocPooled` are not the
/// only handlers that carve guest-visible blocks out of
/// [`crate::guestmem::GuestHeap`]: `utility.library`'s
/// `AllocateTagItems`, `dos.library`'s `AllocDosObject` and
/// `exec.library`'s `CreateIORequest`/`CreateMsgPort` all do too, and
/// every one of them hands the guest a block it can overrun. Since they
/// allocate from the same heap, redzone *space* is already being
/// reserved for them whenever `--sanitize` is on -- only the shadow
/// marking was missing, which is why sharing this one helper is the
/// whole fix rather than a per-module reimplementation.
///
/// Marks the leading and trailing redzones and the alignment slack
/// unaddressable, so any guest access that runs off either end of the
/// block -- including into the padding between the size it asked for
/// and the 8-byte-rounded size it actually got -- is recorded instead
/// of silently landing on a neighboring allocation.
///
/// **Call this *after* any `MEMF_CLEAR` zeroing and after any header
/// the handler writes.** Those writes go through
/// [`AddressSpace::write_u8`]/`write_u32`, which heal shadow bytes to
/// valid as they go; poisoning first would make the handler's own
/// legitimate zeroing of the alignment slack report a violation against
/// itself. Ordering this last is what keeps the runtime's own writes
/// out of the report.
///
/// `mark_data_uninit` requests that the caller-visible bytes be marked
/// as allocated-but-never-written, which only surfaces in a report when
/// uninitialized-read reporting is explicitly turned on (it is off by
/// default -- see `crate::sanitize`). Pass `false` when the handler has
/// already zeroed the block for `MEMF_CLEAR`, since those bytes are
/// then genuinely initialized.
pub(crate) fn poison_allocation_edges<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    mark_data_uninit: bool,
) {
    let Some(extent) = ctx.heap.extent_of_live_alloc(addr) else {
        return;
    };
    let Some(shadow) = ctx.mem.shadow_mut() else {
        return;
    };

    let data_end = extent.user_start + extent.requested_size;
    let user_end = extent.user_start + extent.user_size;

    shadow.mark_unaddressable(
        extent.block_start,
        extent.user_start - extent.block_start,
        PoisonReason::Redzone,
    );
    if mark_data_uninit {
        shadow.mark_uninit(extent.user_start, extent.requested_size);
    }
    shadow.mark_unaddressable(data_end, user_end - data_end, PoisonReason::AlignmentSlack);
    shadow.mark_unaddressable(user_end, extent.block_end - user_end, PoisonReason::Redzone);
}

/// Poisons the whole underlying block of an allocation that is about to
/// be freed, so a later use-after-free read or write is recorded rather
/// than quietly succeeding. A no-op unless `--sanitize` installed a
/// shadow map.
///
/// **Call this *before* `GuestHeap::free`**, while the allocation is
/// still live and its extent still queryable. Marking the block
/// unaddressable is only half of what makes use-after-free detectable;
/// the other half is `crate::guestmem`'s free quarantine holding the
/// address out of circulation, so a subsequent allocation doesn't
/// immediately re-mark these same bytes valid and hide the bug.
pub(crate) fn poison_freed_block<C: Cpu>(ctx: &mut HandlerContext<'_, C>, addr: u32) {
    let Some(extent) = ctx.heap.extent_of_live_alloc(addr) else {
        return;
    };
    let Some(shadow) = ctx.mem.shadow_mut() else {
        return;
    };
    shadow.mark_unaddressable(
        extent.block_start,
        extent.block_end - extent.block_start,
        PoisonReason::Freed,
    );
}

/// `AllocMem` (LVO -198): `D0` = requested byte size, `D1` = requirements
/// (`MEMF_*`). `D0` = the allocated block's address, or `0` on failure --
/// real `AllocMem` never errors out of the call, it just returns `NULL`
/// (see the module docs' NULL-handling section for the `byteSize == 0`
/// case specifically).
fn alloc_mem_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let byte_size = ctx.cpu.data_register(DataRegister(0));
    let requirements = ctx.cpu.data_register(DataRegister(1));
    let addr = alloc_mem_block(ctx, byte_size, requirements);
    ctx.cpu.set_data_register(DataRegister(0), addr);
    Ok(())
}

/// What `AllocMem` does, for the other handlers that allocate for the guest
/// the same way (`AllocRemember`): the block's address, or `0` when
/// `byte_size` is `0` or no region has room.
pub(crate) fn alloc_mem_block<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    byte_size: u32,
    requirements: u32,
) -> u32 {
    if byte_size == 0 {
        return 0;
    }

    let rounded = round_up_8(byte_size);
    // `alloc_with_requested` (rather than plain `alloc`) so the heap
    // records the guest's *true* byteSize alongside the 8-byte-rounded
    // reservation: the difference is alignment slack the guest has no
    // business touching, and this handler is the last place that still
    // knows the unrounded number.
    match ctx.heap.alloc_aligned_for(
        &mut *ctx.mem,
        rounded,
        byte_size,
        placement(requirements),
        MEMBLOCKSIZE,
    ) {
        Ok(addr) => {
            let cleared = requirements & MEMF_CLEAR != 0;
            if cleared {
                for i in 0..rounded {
                    ctx.mem.write_u8(addr.wrapping_add(i), 0);
                }
            } else {
                apply_dirty_fill(ctx, addr, rounded);
            }
            // After the MEMF_CLEAR loop and the dirty fill, never
            // before -- see `poison_allocation_edges`' and
            // `apply_dirty_fill`'s doc comments.
            poison_allocation_edges(ctx, addr, !cleared);
            addr
        }
        // Real AllocMem returns NULL on failure rather than
        // signalling an error to the caller -- this is expected,
        // guest-visible behavior a well-behaved program checks for,
        // not a runtime bug, so it's not a DispatchError.
        Err(_) => 0,
    }
}

/// `AllocAbs` (LVO -204): `D0` = byte size, `A1` = the address the memory
/// MUST be at. `D0` = the block, or `0` when any of it is in use or
/// outside the heap. Semantics from NDK 3.2 `exec.doc`: the block "may not
/// be exactly the same as the requested block because of rounding", but
/// is "guaranteed to contain the requested range" -- so the location is
/// truncated down to an 8-byte [`MEMBLOCKSIZE`] boundary, the size grown by
/// what was cut off and rounded up to 8, and that truncated address is
/// what comes back; `FreeMem` takes either that or the original location
/// (it applies the same truncation). A zero size fails, as for
/// `AllocMem`. The memory is not cleared, which matches real `AllocAbs`
/// (it leaves it to the caller), and under `--sanitize` it reads as
/// uninitialized like any `AllocMem` without `MEMF_CLEAR`.
///
/// Found needed by MMULib's `mmu.library`, which `AllocAbs`es regions of
/// the memory map while it builds its tables (#409).
fn alloc_abs_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let byte_size = ctx.cpu.data_register(DataRegister(0));
    let location = ctx.cpu.address_register(AddressRegister(1));

    let skipped = location & (MEMBLOCKSIZE - 1);
    let start = location - skipped;
    let result = byte_size
        .checked_add(skipped)
        .filter(|_| byte_size != 0)
        .and_then(|grown| {
            let rounded = grown.checked_next_multiple_of(MEMBLOCKSIZE)?;
            let addr = ctx.heap.alloc_abs(&mut *ctx.mem, start, rounded, grown)?;
            Some((addr, rounded))
        });
    match result {
        Some((addr, rounded)) => {
            apply_dirty_fill(ctx, addr, rounded);
            poison_allocation_edges(ctx, addr, true);
            ctx.cpu.set_data_register(DataRegister(0), addr);
        }
        None => ctx.cpu.set_data_register(DataRegister(0), 0),
    }
    Ok(())
}

/// `FreeMem` (LVO -210): `A1` = memory block, `D0` = byte size. See the
/// module docs for the NULL-is-a-no-op and size-mismatch-is-loud-failure
/// decisions.
fn free_mem_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.address_register(AddressRegister(1));
    let byte_size = ctx.cpu.data_register(DataRegister(0));
    free_mem_block(ctx, addr, byte_size)
}

/// What `FreeMem` does, for the other handlers that free what `AllocMem`
/// gave the guest (`FreeRemember`), with the same loud failure for a size
/// that does not match or a block that is not live.
pub(crate) fn free_mem_block<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    byte_size: u32,
) -> Result<(), DispatchError> {
    if addr == 0 {
        // Documented-legal no-op -- see the module docs.
        return Ok(());
    }

    // An address no block starts at, and that is not 8-aligned, is
    // treated as exec's `Deallocate` treats every one: cut back to the
    // 8-byte boundary, the size grown by what was cut and rounded up. That
    // is how a block `AllocAbs` made at an unaligned location is freed
    // with the location and size it was asked for. An address that *is* a
    // live block (a 4-mod-8 `AllocVec` one, say) is taken as it stands.
    let (addr, rounded) =
        if ctx.heap.size_of_live_alloc(addr).is_none() && !addr.is_multiple_of(MEMBLOCKSIZE) {
            let skipped = addr % MEMBLOCKSIZE;
            (
                addr - skipped,
                round_up_8(byte_size.saturating_add(skipped)),
            )
        } else {
            (addr, round_up_8(byte_size))
        };
    let recorded = ctx.heap.size_of_live_alloc(addr);
    match recorded {
        Some(actual) if actual == rounded => {
            // A still-pending SendIO(TR_ADDREQUEST) tracks its
            // timerequest only by this exact address; a guest freeing
            // it without AbortIO/WaitIO first would otherwise leave a
            // dangling PendingTimers entry that later fires against
            // whatever unrelated data a future allocation reuses this
            // address for (see PendingTimer::owner_task's doc).
            // Anywhere in the block: a request embedded in a larger structure
            // is tracked by its own address.
            ctx.timers.remove_within(addr, actual);
            // Before the free, while the extent is still queryable --
            // see `poison_freed_block`'s doc comment.
            poison_freed_block(ctx, addr);
            ctx.heap
                .free(addr)
                .map_err(|e| DispatchError::HandlerFailed {
                    library: "exec.library".to_string(),
                    lvo: -210,
                    handler_name: "FreeMem".to_string(),
                    message: format!(
                        "GuestHeap::free unexpectedly failed for a block it just \
                     confirmed as live at {addr:#010x}: {e}"
                    ),
                })
        }
        Some(actual) => Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -210,
            handler_name: "FreeMem".to_string(),
            message: format!(
                "FreeMem size mismatch at {addr:#010x}: called with byteSize \
                 {byte_size} (rounds to {rounded}), but this block was \
                 allocated with size {actual} -- this looks like a guest bug \
                 (wrong size passed to FreeMem), which would silently corrupt \
                 the free list on real AmigaOS"
            ),
        }),
        None => Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -210,
            handler_name: "FreeMem".to_string(),
            message: format!(
                "FreeMem called on {addr:#010x}, which isn't a currently-live \
                 AllocMem allocation (never allocated, already freed, or not \
                 an AllocMem block at all)"
            ),
        }),
    }
}

/// `AvailMem` (LVO -216): `D1` = attributes (`MEMF_*`). `D0` = total free
/// bytes across the heap, or (if `MEMF_LARGEST` is set) the size of the
/// single largest contiguous free block.
fn avail_mem_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let attributes = ctx.cpu.data_register(DataRegister(1));
    let kind = placement(attributes);
    // Real exec sums (or, for MEMF_LARGEST, takes the maximum over)
    // only the memory headers whose attributes include every requested
    // bit; MEMF_TOTAL reports their whole size, not just the free part.
    // MEMF_TOTAL without a memory layout (a bare heap) still behaves as
    // the plain query, as before.
    let result = if attributes & MEMF_LARGEST != 0 {
        ctx.heap.largest_free_matching(kind)
    } else if let Some(total) = ctx
        .heap
        .capacity_matching(kind)
        .filter(|_| attributes & MEMF_TOTAL != 0)
    {
        total.min(u64::from(u32::MAX)) as u32
    } else {
        ctx.heap.total_free_matching(kind)
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `AllocVec` (LVO -684): `D0` = requested byte size, `D1` = requirements
/// (`MEMF_*`, same meaning as `AllocMem`). `D0` = a pointer to the
/// user-visible block, or `0` on failure. See the module docs'
/// "`AllocVec`/`FreeVec`" section for the header scheme.
fn alloc_vec_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let byte_size = ctx.cpu.data_register(DataRegister(0));
    let requirements = ctx.cpu.data_register(DataRegister(1));

    if byte_size == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    // Real AllocVec is AllocMem(byteSize + 4) with `byteSize + 4` stored in
    // the leading ULONG; the 8-aligned block's rounding gives the guest
    // up to 4 spare bytes past `byteSize`, which are its to use.
    let total = round_up_8(byte_size.saturating_add(ALLOCVEC_HEADER_SIZE));
    let user_rounded = total - ALLOCVEC_HEADER_SIZE;
    match ctx.heap.alloc_aligned_for(
        &mut *ctx.mem,
        total,
        total,
        placement(requirements),
        MEMBLOCKSIZE,
    ) {
        Ok(block) => {
            // Header: `byteSize + 4`, *not* the rounded block size.
            // Measured on real Kickstart 3.1 (r40.68, via Copperline):
            // AllocVec(1, 5, 10, 13, 40) leaves 5, 9, 14, 17, 44 at
            // `ptr[-1]` (issue #360). A guest that reads it back to learn
            // the size (as `FreeVec` itself does) sees exactly that.
            ctx.mem
                .write_u32(block, byte_size.saturating_add(ALLOCVEC_HEADER_SIZE));

            let user_ptr = block.wrapping_add(ALLOCVEC_HEADER_SIZE);
            let cleared = requirements & MEMF_CLEAR != 0;
            if cleared {
                for i in 0..user_rounded {
                    ctx.mem.write_u8(user_ptr.wrapping_add(i), 0);
                }
            } else {
                // The *user* range only, deliberately not the 4-byte
                // header written just above: that header is this
                // runtime's own bookkeeping (`FreeVec` needs it), not
                // memory the guest asked for, and poisoning it would
                // corrupt the allocation rather than the guest's view
                // of it.
                apply_dirty_fill(ctx, user_ptr, user_rounded);
            }
            // Poison the redzones around the *whole* block (header
            // included -- the header is ours, not the guest's, but it
            // sits inside the same heap block, so the redzones bracket
            // both). Done after the header write and the MEMF_CLEAR
            // loop above, per `poison_allocation_edges`' doc. `false`
            // because the data range cannot be described from `block`:
            // that is what the heap knows, so an uninit range starting
            // there would cover the header this handler just wrote.
            poison_allocation_edges(ctx, block, false);
            // Which leaves the guest's own range valid -- `GuestHeap::
            // alloc` cleared the whole block on the way out, which is
            // right for the header but loses the uninitialized state of
            // the part the guest owns. Mark that from `user_ptr`, the
            // one address that excludes the header. (With `MEMF_CLEAR`
            // the block genuinely *is* initialized, so valid -- already
            // the case -- is the correct state and there is nothing to
            // do.)
            if !cleared && let Some(shadow) = ctx.mem.shadow_mut() {
                shadow.mark_uninit(user_ptr, user_rounded);
            }
            ctx.cpu.set_data_register(DataRegister(0), user_ptr);
        }
        Err(_) => {
            // As AllocMem: real AllocVec returns NULL on failure, not an
            // error signal.
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `FreeVec` (LVO -690): `A1` = the user pointer `AllocVec` returned. See
/// the module docs for the NULL-is-a-legal-no-op decision and why this
/// handler never reads guest memory to recover the block size.
fn free_vec_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let user_ptr = ctx.cpu.address_register(AddressRegister(1));

    if user_ptr == 0 {
        // Documented-legal no-op -- see the module docs.
        return Ok(());
    }

    let block = user_ptr.wrapping_sub(ALLOCVEC_HEADER_SIZE);
    if ctx.heap.size_of_live_alloc(block).is_none() {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -690,
            handler_name: "FreeVec".to_string(),
            message: format!(
                "FreeVec called on {user_ptr:#010x} (derived block address \
                 {block:#010x}), which isn't a currently-live AllocVec \
                 allocation (never allocated, already freed, or not an \
                 AllocVec pointer at all)"
            ),
        });
    }

    // A request freed while its timer still counts down must not fire later
    // against whatever is allocated there next (see `free_mem_handler`);
    // the request is the user pointer.
    let size = ctx.heap.size_of_live_alloc(block).unwrap_or(1);
    ctx.timers.remove_within(block, size);
    poison_freed_block(ctx, block);
    ctx.heap
        .free(block)
        .map_err(|e| DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -690,
            handler_name: "FreeVec".to_string(),
            message: format!(
                "GuestHeap::free unexpectedly failed for a block it just \
             confirmed as live at {block:#010x}: {e}"
            ),
        })
}

// --- AllocEntry/FreeEntry: `struct MemList` layout (`<exec/memory.h>`) ---
//
//     struct MemList {
//         struct Node ml_Node;        /* offset  0, 14 bytes */
//         UWORD  ml_NumEntries;       /* offset 14 */
//         struct MemEntry ml_ME[1];   /* offset 16, 8 bytes each:  */
//     };                              /*   me_Reqs/me_Addr (ULONG union) */
//                                     /*   + me_Length (ULONG)           */
/// Byte offset of `ml_NumEntries` (`UWORD`) within a `struct MemList` --
/// right after the 14-byte `struct Node` header.
const ML_NUMENTRIES_OFFSET: u32 = 14;
/// Byte offset of `ml_ME[0]`, the first `struct MemEntry`, within a
/// `struct MemList`.
const ML_FIRST_ENTRY_OFFSET: u32 = 16;
/// `sizeof(struct MemEntry)`: the `me_Reqs`/`me_Addr` union (`ULONG`)
/// plus `me_Length` (`ULONG`).
const MEMENTRY_SIZE: u32 = 8;
/// `AllocEntry`'s documented failure marker: "If enough memory cannot
/// be obtained, then the requirements of the allocation that failed is
/// returned and bit 31 is set" (`exec.doc`, which adds: "WARNING: The
/// result is unusual!  Bit 31 indicates failure.").
const ALLOCENTRY_FAILURE_BIT: u32 = 1 << 31;

/// `exec.library`'s `AllocEntry` (LVO -222: `A0` = a caller-built
/// `struct MemList`). `D0` = a freshly allocated `MemList` of the same
/// shape whose every `me_Addr` holds a newly allocated block of the
/// corresponding `me_Length` bytes (each allocated exactly as
/// [`alloc_mem_handler`] would with that entry's own `me_Reqs` --
/// including honoring `MEMF_CLEAR` per entry, as `exec.doc`'s own
/// example mixes per-entry `MEMF_CLEAR`/`MEMF_PUBLIC` requirements). On
/// failure, `D0` = the *requirements* of the entry that failed with
/// [`ALLOCENTRY_FAILURE_BIT`] (bit 31) set -- the documented, unusual
/// error convention callers test with `BCLR #31,D0`.
///
/// # Partial failure backs out fully (the post-V1.3-SetPatch behavior)
///
/// `exec.doc`'s BUGS section: "If any one of the allocations fails,
/// this function fails to back out fully.  This is fixed by the
/// 'SetPatch' program on V1.3 Workbench disks." This runtime targets
/// KS 3.1 (V40), where that fix has long been ROM behavior, so the
/// fixed semantics are implemented: every block allocated for an
/// earlier entry -- and the new `MemList` itself -- is freed before the
/// failure return, leaking nothing.
///
/// # Node header
///
/// The new `MemList`'s `ln_Type`/`ln_Pri`/`ln_Name` are copied from the
/// caller's template (real `AllocEntry` preserves them -- the caller
/// may rely on the name/priority when the list is later enqueued, e.g.
/// on `TC_MEMENTRY`); `ln_Succ`/`ln_Pred` are written as zero, since
/// the new list isn't on any list yet and the template's own link
/// fields are meaningless to it.
///
/// # Zero-length entries
///
/// An entry with `me_Length == 0` is treated as the failing entry
/// (returning its requirements with bit 31 set): real `AllocEntry` just
/// calls `AllocMem` per entry and treats a `NULL` result as the
/// failure, and `AllocMem(0, ...)` yields `NULL` in this module (see
/// the module docs' NULL-handling section), so this falls out of the
/// same rule rather than being a special case.
fn alloc_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let template = ctx.cpu.address_register(AddressRegister(0));
    let num_entries = u32::from(
        ctx.mem
            .read_u16(template.wrapping_add(ML_NUMENTRIES_OFFSET)),
    );

    // The new MemList, sized for `num_entries` entries. Note
    // `sizeof(struct MemList)` already includes ml_ME[1] (memory.h's
    // own comment), i.e. the header before the entries is 16 bytes.
    let list_size = ML_FIRST_ENTRY_OFFSET + num_entries * MEMENTRY_SIZE;
    let list_rounded = round_up_8(list_size);
    let Ok(list) =
        ctx.heap
            .alloc_aligned_for(&mut *ctx.mem, list_rounded, list_size, 0, MEMBLOCKSIZE)
    else {
        // The MemList struct itself couldn't be allocated. The autodoc
        // only describes the failure return in terms of a failed
        // *entry*; for this case the struct's own (implicit) MEMF_PUBLIC
        // requirement is reported, bit 31 set as always.
        ctx.cpu
            .set_data_register(DataRegister(0), ALLOCENTRY_FAILURE_BIT | MEMF_PUBLIC);
        return Ok(());
    };

    // Node header: ln_Succ/ln_Pred zeroed, ln_Type/ln_Pri/ln_Name
    // copied from the template (bytes 8..14 of the Node) -- see the
    // handler doc.
    ctx.mem.write_u32(list, 0);
    ctx.mem.write_u32(list.wrapping_add(4), 0);
    for off in 8..ML_NUMENTRIES_OFFSET {
        let b = ctx.mem.read_u8(template.wrapping_add(off));
        ctx.mem.write_u8(list.wrapping_add(off), b);
    }
    ctx.mem
        .write_u16(list.wrapping_add(ML_NUMENTRIES_OFFSET), num_entries as u16);

    let mut allocated: Vec<(u32, u32)> = Vec::with_capacity(num_entries as usize);
    for i in 0..num_entries {
        let entry = ML_FIRST_ENTRY_OFFSET + i * MEMENTRY_SIZE;
        let reqs = ctx.mem.read_u32(template.wrapping_add(entry));
        let length = ctx
            .mem
            .read_u32(template.wrapping_add(entry).wrapping_add(4));

        let rounded = round_up_8(length);
        let result = if length == 0 {
            // AllocMem(0) is NULL in this module -- see the handler doc.
            Err(())
        } else {
            // Each entry's me_Reqs picks its memory kind, as AllocMem's
            // requirements do (issue #332).
            ctx.heap
                .alloc_aligned_for(
                    &mut *ctx.mem,
                    rounded,
                    length,
                    placement(reqs),
                    MEMBLOCKSIZE,
                )
                .map_err(|_| ())
        };
        let Ok(addr) = result else {
            // Back out fully -- the V36+/SetPatch-fixed behavior (see
            // the handler doc): free every earlier entry's block and
            // the new MemList itself, then return the failed entry's
            // requirements with bit 31 set. Poison-before-free ordering
            // per `poison_freed_block`'s doc, as `free_mem_handler`.
            for &(block, _) in &allocated {
                poison_freed_block(ctx, block);
                ctx.heap
                    .free(block)
                    .map_err(|e| DispatchError::HandlerFailed {
                        library: "exec.library".to_string(),
                        lvo: -222,
                        handler_name: "AllocEntry".to_string(),
                        message: format!(
                            "GuestHeap::free unexpectedly failed backing out a block \
                             this call just allocated at {block:#010x}: {e}"
                        ),
                    })?;
            }
            poison_freed_block(ctx, list);
            ctx.heap
                .free(list)
                .map_err(|e| DispatchError::HandlerFailed {
                    library: "exec.library".to_string(),
                    lvo: -222,
                    handler_name: "AllocEntry".to_string(),
                    message: format!(
                        "GuestHeap::free unexpectedly failed backing out the MemList \
                         this call just allocated at {list:#010x}: {e}"
                    ),
                })?;
            ctx.cpu
                .set_data_register(DataRegister(0), ALLOCENTRY_FAILURE_BIT | reqs);
            return Ok(());
        };

        // Same per-block treatment as alloc_mem_handler: MEMF_CLEAR
        // zeroing or the --dirty-heap fill first, the sanitizer poison
        // step after (see poison_allocation_edges' doc for the
        // ordering).
        let cleared = reqs & MEMF_CLEAR != 0;
        if cleared {
            for off in 0..rounded {
                ctx.mem.write_u8(addr.wrapping_add(off), 0);
            }
        } else {
            apply_dirty_fill(ctx, addr, rounded);
        }
        poison_allocation_edges(ctx, addr, !cleared);

        ctx.mem.write_u32(list.wrapping_add(entry), addr);
        ctx.mem
            .write_u32(list.wrapping_add(entry).wrapping_add(4), length);
        allocated.push((addr, length));
    }

    // Poison the MemList block's own edges last, after every header and
    // entry write above -- per poison_allocation_edges' doc. `false`
    // because this handler itself initialized every byte the guest will
    // read back.
    poison_allocation_edges(ctx, list, false);
    ctx.cpu.set_data_register(DataRegister(0), list);
    Ok(())
}

/// `exec.library`'s `FreeEntry` (LVO -228: `A0` = a `MemList` as
/// returned by [`alloc_entry_handler`]). No return value. Frees each
/// entry's block (same loud size-mismatch/unknown-address contract as
/// [`free_mem_handler`], trusting each entry's own `me_Length` exactly
/// as real `FreeEntry`'s per-entry `FreeMem` trusts it), then the
/// `MemList` structure itself.
///
/// Entries whose `me_Addr` is `NULL` or whose `me_Length` is 0 are
/// skipped: real `FreeEntry` just calls `FreeMem` per entry, and
/// `FreeMem(NULL, ...)` / a zero `byteSize` are both no-ops there
/// (nothing was allocated to free).
///
/// `FreeEntry(NULL)` is treated as a defensive no-op, matching every
/// other `Free*`/`Delete*` call's NULL tolerance in this module.
fn free_entry_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    free_entry_impl(ctx, list)
}

/// [`free_entry_handler`]'s work on `list`, shared with `RemTask`
/// (`crate::exectask`), which frees every `MemList` on an ending task's
/// `tc_MemEntry` exactly as `FreeEntry` would ("RemTask will
/// automagically free any memory lists attached to the task's
/// tc_MemEntry list" -- NDK 3.2 `exec.doc`). `list == 0` is a no-op.
pub(crate) fn free_entry_impl<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    list: u32,
) -> Result<(), DispatchError> {
    if list == 0 {
        return Ok(());
    }

    let free_block = |ctx: &mut HandlerContext<'_, C>,
                      addr: u32,
                      length: u32,
                      what: &str|
     -> Result<(), DispatchError> {
        let rounded = round_up_8(length);
        match ctx.heap.size_of_live_alloc(addr) {
            Some(actual) if actual == rounded => {
                poison_freed_block(ctx, addr);
                ctx.heap
                    .free(addr)
                    .map_err(|e| DispatchError::HandlerFailed {
                        library: "exec.library".to_string(),
                        lvo: -228,
                        handler_name: "FreeEntry".to_string(),
                        message: format!(
                            "GuestHeap::free unexpectedly failed for a block it just \
                             confirmed as live at {addr:#010x}: {e}"
                        ),
                    })
            }
            Some(actual) => Err(DispatchError::HandlerFailed {
                library: "exec.library".to_string(),
                lvo: -228,
                handler_name: "FreeEntry".to_string(),
                message: format!(
                    "FreeEntry size mismatch freeing {what} at {addr:#010x}: its \
                     recorded length {length} (rounds to {rounded}) doesn't match \
                     the live allocation's size {actual} -- this looks like a \
                     corrupted or hand-altered MemList, which would silently \
                     corrupt the free list on real AmigaOS"
                ),
            }),
            None => Err(DispatchError::HandlerFailed {
                library: "exec.library".to_string(),
                lvo: -228,
                handler_name: "FreeEntry".to_string(),
                message: format!(
                    "FreeEntry called on {what} at {addr:#010x}, which isn't a \
                     currently-live allocation (never allocated, already freed, \
                     or not an AllocEntry result at all)"
                ),
            }),
        }
    };

    let num_entries = u32::from(ctx.mem.read_u16(list.wrapping_add(ML_NUMENTRIES_OFFSET)));
    for i in 0..num_entries {
        let entry = list.wrapping_add(ML_FIRST_ENTRY_OFFSET + i * MEMENTRY_SIZE);
        let addr = ctx.mem.read_u32(entry);
        let length = ctx.mem.read_u32(entry.wrapping_add(4));
        if addr == 0 || length == 0 {
            // Nothing was allocated here -- see the handler doc.
            continue;
        }
        free_block(ctx, addr, length, "a MemEntry block")?;
    }

    let list_size = ML_FIRST_ENTRY_OFFSET + num_entries * MEMENTRY_SIZE;
    free_block(ctx, list, list_size, "the MemList structure")
}

/// `CreatePool`/`DeletePool`/`AllocPooled`/`FreePooled`'s pool-header
/// size: one `u32` holding the pool's `requirements` (`MEMF_*`, applied
/// to every subsequent `AllocPooled` from it, since that call takes no
/// flags of its own), rounded up to [`MEMBLOCKSIZE`] like any other
/// block.
const POOL_HEADER_SIZE: u32 = 8;

/// `exec.library`'s `CreatePool` (LVO -696: `D0` = `requirements`
/// (`MEMF_*`), `D1` = `puddleSize`, `D2` = `threshSize`). `D0` = an
/// opaque pool handle, or `0` on failure.
///
/// Real `CreatePool` carves memory in `puddleSize`-sized chunks
/// ("puddles"), sub-allocating individual `AllocPooled` requests from
/// them (falling back to a direct allocation for anything bigger than
/// `threshSize`) -- an optimization to avoid `GuestHeap`'s free-list
/// overhead for many small, same-lifetime allocations. This runtime's
/// flat model has no such overhead to avoid, so `puddleSize`/
/// `threshSize` are accepted and ignored (same "flat memory makes the
/// distinction moot" stance [`MEMF_CHIP`]/[`MEMF_FAST`] already take):
/// every `AllocPooled` becomes its own direct [`GuestHeap`] allocation,
/// same as [`alloc_mem_handler`]. The pool "handle" this returns is
/// just a small header block recording `requirements` -- see
/// [`POOL_HEADER_SIZE`].
fn create_pool_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let requirements = ctx.cpu.data_register(DataRegister(0));
    // D1 (puddleSize) and D2 (threshSize) are intentionally unused --
    // see this handler's doc comment.

    match ctx.heap.alloc_aligned_for(
        &mut *ctx.mem,
        POOL_HEADER_SIZE,
        POOL_HEADER_SIZE,
        0,
        MEMBLOCKSIZE,
    ) {
        Ok(pool) => {
            ctx.mem.write_u32(pool, requirements);
            ctx.cpu.set_data_register(DataRegister(0), pool);
        }
        Err(_) => ctx.cpu.set_data_register(DataRegister(0), 0),
    }
    Ok(())
}

/// `exec.library`'s `DeletePool` (LVO -702: `A0` = pool handle). No
/// return value.
///
/// **Known simplification**: real `DeletePool` frees every outstanding
/// `AllocPooled` allocation from the pool along with the pool itself in
/// one shot (a common, well-behaved idiom: allocate many same-lifetime
/// items, then `DeletePool` once instead of `FreePooled`-ing each).
/// Since this runtime doesn't track pool membership (each `AllocPooled`
/// is an independent [`GuestHeap`] allocation, indistinguishable from
/// any other once made), this only frees the header block -- any
/// still-live `AllocPooled` blocks from it leak for the rest of this
/// process's run. Harmless for a single CLI invocation (the guest never
/// observes it, and the whole host process exits when the program
/// does, reclaiming everything) but worth remembering if a future
/// corpus binary's behavior ever depends on `GuestHeap` exhaustion.
fn delete_pool_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let pool = ctx.cpu.address_register(AddressRegister(0));
    if pool == 0 {
        // Not documented either way; treated as a no-op defensively,
        // matching every other *Free*/Delete* call's NULL tolerance in
        // this module.
        return Ok(());
    }
    // Best-effort: if the handle isn't actually live (e.g. a double
    // DeletePool), there's nothing meaningful left to free -- silently
    // succeed rather than erroring, since DeletePool has no failure
    // return value to report through anyway.
    let _ = ctx.heap.free(pool);
    Ok(())
}

/// `exec.library`'s `AllocPooled` (LVO -708: `A0` = pool handle, `D0` =
/// byte size). `D0` = the allocated block's address, or `0` on failure
/// -- see [`create_pool_handler`] for why this is just a direct
/// [`GuestHeap`] allocation, sized and `MEMF_CLEAR`-cleared exactly as
/// [`alloc_mem_handler`] does (reading `requirements` back out of the
/// pool header, since `AllocPooled` itself takes no flags argument).
fn alloc_pooled_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let pool = ctx.cpu.address_register(AddressRegister(0));
    let byte_size = ctx.cpu.data_register(DataRegister(0));

    if byte_size == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    // The pool header `CreatePool` made, the one block this reads its flags
    // from: anything else is a stale or made-up handle, whose first
    // longword would be taken for the `MEMF_*` flags of every block.
    if ctx.heap.size_of_live_alloc(pool).is_none() {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -708,
            handler_name: "AllocPooled".to_string(),
            message: format!(
                "AllocPooled({pool:#010x}): not a pool CreatePool returned (never made, \
                 or already deleted)"
            ),
        });
    }
    let requirements = ctx.mem.read_u32(pool);
    let rounded = round_up_8(byte_size);
    match ctx.heap.alloc_aligned_for(
        &mut *ctx.mem,
        rounded,
        byte_size,
        placement(requirements),
        MEMBLOCKSIZE,
    ) {
        Ok(addr) => {
            let cleared = requirements & MEMF_CLEAR != 0;
            if cleared {
                for i in 0..rounded {
                    ctx.mem.write_u8(addr.wrapping_add(i), 0);
                }
            } else {
                apply_dirty_fill(ctx, addr, rounded);
            }
            poison_allocation_edges(ctx, addr, !cleared);
            ctx.cpu.set_data_register(DataRegister(0), addr);
        }
        Err(_) => ctx.cpu.set_data_register(DataRegister(0), 0),
    }
    Ok(())
}

/// `exec.library`'s `FreePooled` (LVO -714: `A0` = pool handle, `A1` =
/// memory block, `D0` = byte size). No return value. Same size-mismatch
/// loud-failure contract as [`free_mem_handler`] (`A0`, the pool
/// handle, isn't otherwise consulted -- this runtime's `AllocPooled`
/// blocks aren't actually sub-allocated from any particular pool's own
/// memory, so there's nothing pool-specific to validate beyond the
/// block itself being a live allocation of the claimed size).
fn free_pooled_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.address_register(AddressRegister(1));
    let byte_size = ctx.cpu.data_register(DataRegister(0));

    if addr == 0 {
        return Ok(());
    }

    let rounded = round_up_8(byte_size);
    match ctx.heap.size_of_live_alloc(addr) {
        Some(actual) if actual == rounded => {
            ctx.timers.remove_within(addr, actual); // see `free_mem_handler`
            poison_freed_block(ctx, addr);
            ctx.heap
                .free(addr)
                .map_err(|e| DispatchError::HandlerFailed {
                    library: "exec.library".to_string(),
                    lvo: -714,
                    handler_name: "FreePooled".to_string(),
                    message: format!(
                        "GuestHeap::free unexpectedly failed for a block it just \
                         confirmed as live at {addr:#010x}: {e}"
                    ),
                })
        }
        Some(actual) => Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -714,
            handler_name: "FreePooled".to_string(),
            message: format!(
                "FreePooled size mismatch at {addr:#010x}: called with byteSize \
                 {byte_size} (rounds to {rounded}), but the live allocation there \
                 is {actual} bytes"
            ),
        }),
        None => Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -714,
            handler_name: "FreePooled".to_string(),
            message: format!(
                "FreePooled called on {addr:#010x}, which isn't a currently-live \
                 allocation (never allocated, already freed, or not an \
                 AllocPooled pointer at all)"
            ),
        }),
    }
}

/// `CopyMem`/`CopyMemQuick` (LVOs -624/-630): `A0` = source, `A1` =
/// dest, `D0` = size in bytes. No return value. Real `CopyMemQuick`
/// additionally requires long-word alignment and a size that's a
/// multiple of 4, but since this handler just copies bytes either way
/// (no SIMD/longword-move optimization to actually differ on), both
/// share one implementation. Copies via an intermediate host `Vec`
/// rather than reading and writing guest memory byte-by-byte in the
/// same pass, so an overlapping copy (real `CopyMem`'s documented
/// "not supported" case) still behaves predictably here instead of
/// corrupting data depending on copy direction.
///
/// The value copy goes through [`crate::memory::AddressSpace::
/// peek_u8`]/[`crate::memory::AddressSpace::poke_u8`], not the checked
/// [`crate::memory::AddressSpace::read_u8`]/[`crate::memory::
/// AddressSpace::write_u8`]: this handler only moves bytes, it never
/// looks at them, so a checked read would report every `Uninit`
/// source byte as a genuine uninitialized read and a checked write
/// would wrongly promote it to `Valid` at the destination (issue #232
/// -- a `realloc`-style copy of a half-filled buffer is exactly the
/// common case this used to drown real reports under).
/// [`crate::sanitize::ShadowMap::copy_range`] is the sanitizer's own
/// explicit propagation for this access instead: an `Uninit` source
/// byte stays `Uninit` at the destination, and an `Unaddressable` one
/// (e.g. a copy sourced from freed memory) still reports.
fn copy_mem_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let source = ctx.cpu.address_register(AddressRegister(0));
    let dest = ctx.cpu.address_register(AddressRegister(1));
    let size = ctx.cpu.data_register(DataRegister(0));
    if size == 0 {
        return Ok(());
    }
    // A size past the end of guest memory can't be a real copy: fail
    // loudly (it would be a bus error on hardware) instead of committing
    // the host to a multi-gigabyte buffer and billions of peeks (#361).
    if !crate::guestmem::guest_range_mapped(ctx.mem, source, u64::from(size))
        || !crate::guestmem::guest_range_mapped(ctx.mem, dest, u64::from(size))
    {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -624,
            handler_name: "CopyMem".to_string(),
            message: format!(
                "CopyMem({source:#010x}, {dest:#010x}, {size}): a range runs outside guest memory"
            ),
        });
    }

    let mut buf = Vec::with_capacity(size as usize);
    for i in 0..size {
        buf.push(ctx.mem.peek_u8(source.wrapping_add(i)));
    }
    for (i, b) in buf.into_iter().enumerate() {
        ctx.mem.poke_u8(dest.wrapping_add(i as u32), b);
    }
    if let Some(shadow) = ctx.mem.shadow_mut() {
        shadow.copy_range(source, dest, size);
    }
    Ok(())
}

/// `exec.library`'s `CacheControl` (LVO -648: `D0` = `cacheBits`, `D1`
/// = `cacheMask`). `D0` = the `CACRF_*` state *before* this call --
/// bits named in `cacheMask` are set to the corresponding bit of
/// `cacheBits`; every other bit is left alone. `cacheMask == 0` is
/// therefore a pure query (real, documented behavior -- "if
/// `cacheMask` is 0, the state is not changed").
///
/// This is bookkeeping only, not a real enable/disable switch: the
/// bits themselves live in guest memory at [`CACHE_BITS_ADDR`] (single
/// source of truth, no host-side mirror -- same convention
/// `crate::exectask`'s module docs establish for task/signal state),
/// seeded to [`crate::dispatch::Runtime::new`]'s "everything enabled"
/// default. Found missing while running the real `CPU` command
/// (Workbench 3.1.4 `C:`), which queries this to report the current
/// cache/burst state.
///
/// **Known limitation (issue #148):** `--cache`'s modeled instruction
/// cache (`crate::memory::FlatMemory`'s `IcacheModel`) does not
/// consult `CACRF_EnableI` here at all -- `--cache` is an
/// unconditional CLI-level choice for the whole run (see that flag's
/// doc), so a guest that calls `CacheControl` to disable caching
/// keeps running with the model active regardless. Only
/// `CacheClearU`/`CacheClearE` below actually reach the model.
fn cache_control_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let cache_bits = ctx.cpu.data_register(DataRegister(0));
    let cache_mask = ctx.cpu.data_register(DataRegister(1));

    let old = ctx.mem.read_u32(CACHE_BITS_ADDR);
    let new = (old & !cache_mask) | (cache_bits & cache_mask);
    ctx.mem.write_u32(CACHE_BITS_ADDR, new);
    // Keep the CPU's own cache-control register in step (the 060's CACR),
    // as the real 68060.library's CacheControl() patch does.
    ctx.cpu.note_cache_control(new);

    ctx.cpu.set_data_register(DataRegister(0), old);
    Ok(())
}

/// `exec.library`'s `CacheClearU` (LVO -636, no args, `void`): "Flush
/// out the contents of any CPU instruction and data caches... Caches
/// must be cleared after *any* operation that could cause invalid or
/// stale data" -- self-modifying code, building jump tables, relocating
/// code, loading code from disk (`exec.doc`'s own examples, the last of
/// which is exactly what [`crate::execlib`]'s disk-library loading does
/// on every `OpenLibrary`). Without `--cache` there is no real cache to
/// flush (guest code is read fresh from guest memory on every fetch,
/// same "nothing here is ever actually cached" reasoning as
/// [`cache_control_handler`]'s doc), so this stays a genuine no-op in
/// that case; with `--cache` (issue #148) it invalidates the modeled
/// instruction cache (`AddressSpace::invalidate_icache`, a no-op of
/// its own when no cache is installed), and with `--mem-wait` the
/// modeled data cache too (`AddressSpace::invalidate_dcache`) -- this
/// is the *unified* clear, so it flushes both, as the real one does.
/// Found running the real SAS/C `sc` compiler's
/// `sc1.library`, which calls this immediately after its own
/// disk-library init code runs.
fn cache_clear_u_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.mem.invalidate_icache();
    ctx.mem.invalidate_dcache();
    Ok(())
}

/// `CACRF_ClearI` (`exec/execbase.h`): "Clear instruction cache".
const CACRF_CLEAR_I: u32 = 1 << 3;

/// `CACRF_ClearD` (`exec/execbase.h`, `(1UL<<11)`): "Clear data
/// cache". Acted on since `--mem-wait` gave this runtime a data cache
/// to clear (issue #148) -- and acted on *independently* of
/// [`CACRF_CLEAR_I`], because the documented reason a guest clears one
/// and not the other is that it means one and not the other: after a
/// DMA transfer or a buffer rewrite it clears `D`, after building code
/// it clears `I`. Flushing the wrong model would silently change
/// `--clock-mhz` timings for a guest that asked correctly.
const CACRF_CLEAR_D: u32 = 1 << 11;

/// `exec.library`'s `CacheClearE` (LVO -642: `A0` = `address`, `D0` =
/// `length`, `D1` = `caches`, `void`): the range-qualified sibling of
/// [`cache_clear_u_handler`].
///
/// `address`/`length` are ignored even with `--cache` installed: real
/// `CacheClearE` explicitly documents the latitude to do this ("the
/// function will determine the most efficient way to implement the
/// operation... the entire cache may be cleared" -- real 68030
/// hardware does exactly this for "some cache systems" per that same
/// note), and [`AddressSpace::invalidate_icache`] always clears
/// everything for the same reason (see its own doc) -- there is no
/// cached *data* to lose by over-invalidating, only hit/miss timing to
/// reset. `caches`' [`CACRF_CLEAR_I`] and [`CACRF_CLEAR_D`] bits are
/// honored separately -- see `CACRF_CLEAR_D`'s doc -- so a guest that
/// clears only the data cache keeps its modeled instruction-cache
/// residency, and vice versa. A `caches` of `0` does nothing, as on
/// real hardware.
fn cache_clear_e_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let caches = ctx.cpu.data_register(DataRegister(1));
    if caches & CACRF_CLEAR_I != 0 {
        ctx.mem.invalidate_icache();
    }
    if caches & CACRF_CLEAR_D != 0 {
        ctx.mem.invalidate_dcache();
    }
    Ok(())
}

/// End of the address range `TypeOfMem` reports as chip RAM (2 MiB, the
/// most chip RAM an OCS/ECS machine has).
const CHIP_RAM_END: u32 = 0x20_0000;

/// `TypeOfMem` (LVO -534): `A1` = address, `D0` = attributes. With a
/// memory layout (every real run) this is the `mh_Attributes` of the
/// region containing the address -- exactly what real exec reports (chip
/// `0x703`, Zorro II fast `0x605`, ... see
/// [`crate::memmap::MemoryRegion::attributes`]) -- and `0` outside every
/// region. A bare heap has no layout and only exists in unit tests; it
/// falls back to the old address-based guess (`0..2 MiB` is
/// `MEMF_PUBLIC | MEMF_CHIP`, the rest of RAM `MEMF_PUBLIC | MEMF_FAST`,
/// past RAM `0`) using [`CHIP_RAM_END`].
fn type_of_mem_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.address_register(AddressRegister(1));
    // With a memory layout, the attributes of the region the address is
    // in -- exactly what real exec reports (the owning MemHeader's
    // mh_Attributes) -- and 0 outside every region. A bare heap has no
    // layout, so those fall back to the address-based guess below.
    let attributes = if let Some(attrs) = ctx.heap.attributes_at(addr) {
        attrs
    } else if ctx.heap.has_layout() || (addr as usize) >= ctx.mem.len() {
        // Outside every region of the layout (or, for a bare heap,
        // past the end of RAM).
        0
    } else if addr < CHIP_RAM_END {
        MEMF_PUBLIC | MEMF_CHIP
    } else {
        MEMF_PUBLIC | MEMF_FAST
    };
    ctx.cpu.set_data_register(DataRegister(0), attributes);
    Ok(())
}

/// Registers every T16 `exec.library` memory-allocation handler onto
/// [`EXEC_LIBRARY_BASE`], looked up by name through [`EXEC_LVOS`] (the T7
/// table), following [`crate::dosfile::register_dos_handlers`]'s
/// registration pattern. Called unconditionally from
/// [`crate::dispatch::Runtime::new`].
pub fn register_execmem_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    EXEC_LIBRARY_BASE,
                    EXEC_LVOS,
                    "exec.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in EXEC_LVOS: {e}", $name));
        };
    }
    reg!("AllocMem", alloc_mem_handler::<C>);
    reg!("TypeOfMem", type_of_mem_handler::<C>);
    reg!("AllocAbs", alloc_abs_handler::<C>);
    reg!("FreeMem", free_mem_handler::<C>);
    reg!("AvailMem", avail_mem_handler::<C>);
    reg!("AllocVec", alloc_vec_handler::<C>);
    reg!("FreeVec", free_vec_handler::<C>);
    reg!("AllocEntry", alloc_entry_handler::<C>);
    reg!("FreeEntry", free_entry_handler::<C>);
    reg!("CopyMem", copy_mem_handler::<C>);
    reg!("CopyMemQuick", copy_mem_handler::<C>);
    reg!("CacheControl", cache_control_handler::<C>);
    reg!("CacheClearU", cache_clear_u_handler::<C>);
    reg!("CacheClearE", cache_clear_e_handler::<C>);
    reg!("CreatePool", create_pool_handler::<C>);
    reg!("DeletePool", delete_pool_handler::<C>);
    reg!("AllocPooled", alloc_pooled_handler::<C>);
    reg!("FreePooled", free_pooled_handler::<C>);
}

#[cfg(test)]
// Test programs below build a `Vec<u16>` word-at-a-time via a sequence of
// `.push()` calls immediately after `Vec::new()` (mirroring the style
// `dispatch.rs`/`dosfile.rs`'s own hand-assembled-program tests use) --
// `vec![]` would be equally correct but much harder to annotate with a
// per-word comment naming the instruction/operand it encodes.
#[allow(clippy::vec_init_then_push)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::memory::{AddressSpace, FlatMemory};
    use crate::memory::{DcacheGeometry, MemWaitCosts};

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    /// `move.l #imm32,Dn`.
    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    /// `move.l #imm32,An`.
    fn move_imm_to_a(n: u16) -> u16 {
        0x207C | (n << 9)
    }

    /// `move.l D0,Dn`.
    fn move_d0_to_d(n: u16) -> u16 {
        0x2000 | (n << 9)
    }

    /// `move.l D0,An`.
    fn move_d0_to_a(n: u16) -> u16 {
        0x2040 | (n << 9)
    }

    /// `movea.l #EXEC_LIBRARY_BASE,a6` -- points A6 at exec.library,
    /// since `Runtime::new` seeds A6 with `DOS_LIBRARY_BASE` (a Phase 1
    /// compatibility shim -- see its docs), but these tests need A6 =
    /// `EXEC_LIBRARY_BASE` to call exec.library LVOs. Loading the
    /// well-known constant directly (rather than indirecting through
    /// `move.l 4.w,a6`, i.e. reading `AbsExecBase`) is simpler and
    /// exercises the same effective A6 value real startup code would end
    /// up with.
    fn movea_exec_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
        ]
    }

    /// `jsr <disp16>(a6)`.
    fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
        [0x4EAE, disp as u16]
    }

    const RTS: u16 = 0x4E75;

    /// Builds a `Runtime` around `words`, with A6 pointed at
    /// `EXEC_LIBRARY_BASE` (see [`MOVEA_4W_TO_A6`]'s docs) -- callers
    /// should *not* prepend that themselves, [`program`] does it.
    fn runtime_with_program(words: &[u16]) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        let load_end = entry + 0x400;
        Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        )
    }

    /// Prepends the A6-fixup to `words` before building the runtime.
    fn program(words: &[u16]) -> Runtime<M68kCpu> {
        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(words);
        runtime_with_program(&full)
    }

    #[test]
    fn dirty_heap_fills_a_non_memf_clear_block_with_the_poison_pattern() {
        // Issue #80: without --dirty-heap a fresh block reads as the
        // zeros volamos's memory starts as, so a guest relying on
        // uncleared memory being zero takes the lucky path every time
        // and its bug stays hidden. With the fill on, the debris is
        // real -- as it is on hardware.
        let mut words = Vec::new();
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = 0, i.e. NO MEMF_CLEAR
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198));
        words.push(RTS);

        let mut rt = program(&words);
        rt.enable_dirty_heap();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let addr = code as u32;
        assert_ne!(addr, 0, "AllocMem(64) should not return NULL");

        for i in 0..64u32 {
            assert_eq!(
                rt.memory().read_u8(addr + i),
                crate::guestmem::DIRTY_HEAP_FILL_BYTE,
                "byte {i} of a non-MEMF_CLEAR block should carry the poison pattern"
            );
        }
    }

    #[test]
    fn dirty_heap_does_not_override_memf_clear() {
        // MEMF_CLEAR is a documented guarantee of zeroed memory. A
        // guest that asks for it is entitled to zeros whatever
        // debugging flags the host was given, so --dirty-heap must not
        // touch those allocations.
        let mut words = Vec::new();
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1));
        words.push((MEMF_CLEAR >> 16) as u16);
        words.push(MEMF_CLEAR as u16);
        words.extend_from_slice(&jsr_disp16_a6(-198));
        words.push(RTS);

        let mut rt = program(&words);
        rt.enable_dirty_heap();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let addr = code as u32;

        for i in 0..64u32 {
            assert_eq!(rt.memory().read_u8(addr + i), 0, "MEMF_CLEAR still wins");
        }
    }

    #[test]
    fn dirty_heap_and_uninit_reporting_compose_instead_of_cancelling() {
        // The trap issue #80 flagged: the fill's writes go through the
        // checked path and so heal their own shadow bytes to valid. If
        // the fill ran *after* `poison_allocation_edges` every byte
        // would end up marked initialised and --sanitize-uninit would
        // report nothing at all -- two features that each look correct
        // in isolation, silently neutralising each other. The fill
        // therefore happens at the same point as the MEMF_CLEAR
        // zeroing, before the poison step re-marks the user range.
        let mut words = Vec::new();
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // no MEMF_CLEAR
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198));
        words.push(RTS);

        let mut rt = program(&words);
        rt.enable_dirty_heap();
        // `program()` doesn't install a shadow map, so do it explicitly
        // -- the point of this test is the interaction between the two
        // features, which needs both switched on.
        rt.memory_mut().enable_sanitizer();
        rt.enable_heap_sanitizer();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let addr = code as u32;

        let shadow = rt.memory().shadow().expect("sanitizer was enabled above");
        assert_eq!(
            shadow.state(addr),
            crate::sanitize::ShadowState::Uninit,
            "the filled bytes must still read as uninitialised, or --dirty-heap \
             would silence --sanitize-uninit entirely"
        );
    }

    #[test]
    fn a_recycled_alloc_vec_block_is_no_longer_a_freed_block() {
        // Issue #95: FreeVec poisons the block, and the heap hands the
        // same addresses back out once the free quarantine releases
        // them. If the allocation path leaves that poison in place,
        // both the handler's own AllocVec header write and every write
        // the guest makes into its brand-new buffer are reported as
        // use-after-free -- and at one violation per byte the run slows
        // to a crawl.
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = 0, no MEMF_CLEAR
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-684)); // AllocVec
        words.push(0x2240); // movea.l d0,a1 (A1 = the block to free)
        words.extend_from_slice(&jsr_disp16_a6(-690)); // FreeVec
        words.push(move_imm_to_d(0)); // same size again
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-684)); // AllocVec
        words.push(0x2040); // movea.l d0,a0
        words.push(0x10bc); // move.b #1,(a0) -- the guest's first write
        words.push(0x0001);
        words.push(RTS);

        let mut rt = program(&words);
        rt.memory_mut().enable_sanitizer();
        rt.enable_heap_sanitizer();
        // No quarantine, so the second AllocVec is handed the block the
        // FreeVec just poisoned -- the whole point of the test. With the
        // default budget a block this small is held back instead, and
        // the run never recycles anything.
        rt.heap_mut().set_quarantine_budget(0);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let addr = code as u32;

        assert_ne!(
            addr, 0,
            "both allocations must succeed for this to test anything"
        );
        let shadow = rt.memory().shadow().expect("sanitizer was enabled above");
        assert_eq!(
            shadow.violation_count(),
            0,
            "writing into a freshly allocated block must not be reported, \
             whatever that memory was used for before"
        );
        assert_ne!(
            shadow.state(addr),
            crate::sanitize::ShadowState::Unaddressable,
            "the recycled block must not still be marked as freed"
        );
    }

    #[test]
    fn a_genuine_use_after_free_is_still_reported() {
        // The guard rail on the issue #95 fix: `GuestHeap::alloc` clears
        // the whole block it hands out, so it must be the *handing out*
        // that clears the poison and not, say, the free-list bookkeeping
        // -- a block that has been freed and not yet reallocated has to
        // stay poisoned, or `--sanitize` would have stopped detecting
        // use-after-free altogether. 64 bytes is far below the default
        // quarantine budget, so this block is held back rather than
        // recycled and the dangling pointer really does point at poison.
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = 0, no MEMF_CLEAR
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-684)); // AllocVec
        words.push(move_d0_to_d(2)); // keep the pointer in D2
        words.push(move_d0_to_a(1)); // A1 = the block to free
        words.extend_from_slice(&jsr_disp16_a6(-690)); // FreeVec
        words.push(0x2242); // movea.l d2,a1 -- the now-dangling pointer
        words.push(0x12bc); // move.b #1,(a1) -- use after free
        words.push(0x0001);
        words.push(move_d0_to_d(0));
        words.push(RTS);

        let mut rt = program(&words);
        rt.memory_mut().enable_sanitizer();
        rt.enable_heap_sanitizer();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        let shadow = rt.memory().shadow().expect("sanitizer was enabled above");
        assert_eq!(
            shadow.violation_count(),
            1,
            "writing through a pointer whose block was freed must still be reported"
        );
        let violation = &shadow.violations()[0];
        assert_eq!(violation.kind, crate::sanitize::ViolationKind::InvalidWrite);
        assert_eq!(violation.reason, Some(crate::sanitize::PoisonReason::Freed));
    }

    #[test]
    fn alloc_mem_with_memf_clear_zeroes_and_alloc_free_round_trips() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = MEMF_CLEAR
        words.push((MEMF_CLEAR >> 16) as u16);
        words.push(MEMF_CLEAR as u16);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // AllocMem: D0 = addr
        words.push(move_d0_to_a(1)); // A1 = addr (survives FreeMem call)
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "AllocMem(64) should not return NULL");
        let addr = code as u32;

        // MEMF_CLEAR: every byte in the block should be zero. Poison the
        // block first via direct memory access isn't possible post-run
        // (no mutable accessor), so instead just check the returned
        // region reads as zero, which is what MEMF_CLEAR guarantees.
        for i in 0..64u32 {
            assert_eq!(
                rt.memory().read_u8(addr + i),
                0,
                "MEMF_CLEAR should zero every byte of the allocated block"
            );
        }
    }

    #[test]
    fn alloc_mem_zero_size_returns_null() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 0
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1)); // D1 = 0 (no requirements)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // AllocMem: D0 = 0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "AllocMem(0) should return NULL");
    }

    #[test]
    fn alloc_then_free_mem_round_trip_reuses_the_block() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(16);
        words.push(move_imm_to_d(1)); // D1 = 0 (no requirements)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // AllocMem
        words.push(move_d0_to_a(1)); // A1 = addr (for FreeMem)
        words.push(move_d0_to_d(2)); // D2 = addr (kept for the exit code)
        words.push(move_imm_to_d(0)); // D0 = byteSize again (FreeMem's arg)
        words.push(0);
        words.push(16);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // FreeMem
        // exit code = D2 (the originally allocated address) -- nonzero
        // proves AllocMem succeeded, and the run completing at all
        // (rather than a HandlerFailed) proves FreeMem accepted it.
        words.push(0x2002); // move.l D2,D0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0);
    }

    #[test]
    fn free_mem_null_is_a_no_op() {
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = 0
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0 (byteSize, irrelevant for NULL)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // FreeMem(NULL, 0)
        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("FreeMem(NULL) should be a no-op, not an error");
        assert_eq!(code, 0);
    }

    #[test]
    fn free_mem_wrong_size_is_a_loud_diagnostic() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(16);
        words.push(move_imm_to_d(1)); // D1 = 0
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // AllocMem(16)
        words.push(move_d0_to_a(1)); // A1 = addr
        words.push(move_imm_to_d(0)); // D0 = 8 (WRONG size for FreeMem)
        words.push(0);
        words.push(8);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // FreeMem(addr, 8) -- mismatch
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("size mismatch"),
            "expected a size-mismatch diagnostic, got: {msg}"
        );
    }

    #[test]
    fn free_mem_unknown_address_is_a_loud_diagnostic() {
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = some never-allocated address
        words.push((TRAP_TABLE_END >> 16) as u16);
        words.push((TRAP_TABLE_END + 0x1000) as u16);
        words.push(move_imm_to_d(0)); // D0 = 16
        words.push(0);
        words.push(16);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // FreeMem
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("isn't a currently-live"),
            "expected an unknown-address diagnostic, got: {msg}"
        );
    }

    #[test]
    fn alloc_vec_free_vec_round_trip_including_null() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(20);
        words.push(move_imm_to_d(1)); // D1 = MEMF_CLEAR
        words.push((MEMF_CLEAR >> 16) as u16);
        words.push(MEMF_CLEAR as u16);
        words.extend_from_slice(&jsr_disp16_a6(-684)); // AllocVec: D0 = user ptr
        words.push(move_d0_to_d(2)); // D2 = user ptr (kept for the exit code)
        words.push(move_d0_to_a(1)); // A1 = user ptr (for FreeVec)
        words.extend_from_slice(&jsr_disp16_a6(-690)); // FreeVec
        // FreeVec(NULL) too -- should also be a no-op.
        words.push(move_imm_to_a(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-690)); // FreeVec(NULL)
        words.push(0x2002); // move.l D2,D0 (exit code = the AllocVec'd ptr)
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "AllocVec should not return NULL");
    }

    #[test]
    fn alloc_vec_memf_clear_zeroes_the_user_visible_region() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(32);
        words.push(move_imm_to_d(1)); // D1 = MEMF_CLEAR
        words.push((MEMF_CLEAR >> 16) as u16);
        words.push(MEMF_CLEAR as u16);
        words.extend_from_slice(&jsr_disp16_a6(-684)); // AllocVec
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0);
        let addr = code as u32;
        for i in 0..32u32 {
            assert_eq!(rt.memory().read_u8(addr + i), 0);
        }
        // The header (the ULONG just before the returned pointer) holds
        // `byteSize + 4` *unrounded*, as measured on real Kickstart 3.1
        // (Copperline, issue #360): 32 + 4 = 36, even though the block
        // itself is rounded up to 40.
        let total = rt.memory().read_u32(addr - 4);
        assert_eq!(total, 36);
    }

    /// Runs `AllocMem(100)` (`vec == false`) or `AllocVec(100)` and returns
    /// the pointer, after `pad_words` NOPs that grow the loaded program.
    fn alloc_address_with_program_padding(vec: bool, pad_words: usize) -> u32 {
        let mut words = vec![0x4E71; pad_words]; // NOP
        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(100);
        words.push(move_imm_to_d(1)); // D1 = MEMF_ANY
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(if vec { -684 } else { -198 }));
        words.push(RTS);
        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0);
        code as u32
    }

    /// Issue #355: exec's blocks sit on an 8-byte boundary whatever the
    /// program size, and `AllocVec`'s 4-byte size header makes its result
    /// 4 mod 8 -- not an address that moves with the code size.
    #[test]
    fn alloc_mem_is_8_aligned_and_alloc_vec_4_mod_8_whatever_the_program_size_355() {
        for pad_words in 0..=4 {
            let mem = alloc_address_with_program_padding(false, pad_words);
            assert_eq!(mem % 8, 0, "AllocMem {mem:#x} with {pad_words} pad words");
            let vec = alloc_address_with_program_padding(true, pad_words);
            assert_eq!(vec % 8, 4, "AllocVec {vec:#x} with {pad_words} pad words");
        }
    }

    #[test]
    fn free_vec_unknown_pointer_is_a_loud_diagnostic() {
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = some never-allocated address
        words.push((TRAP_TABLE_END >> 16) as u16);
        words.push((TRAP_TABLE_END + 0x2000) as u16);
        words.extend_from_slice(&jsr_disp16_a6(-690)); // FreeVec
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("isn't a currently-live"),
            "expected an unknown-pointer diagnostic, got: {msg}"
        );
    }

    #[test]
    fn avail_mem_total_and_largest() {
        // First: query AvailMem() (D1 = 0) before any allocation, save
        // the result in D2. Then AllocMem a chunk, then query
        // AvailMem(MEMF_LARGEST) into D3, exit code = D2 - (post-alloc
        // total), which should be nonzero (D2 was the larger, pristine
        // total), proving the allocation reduced free space.
        let mut words = Vec::new();
        words.push(move_imm_to_d(1)); // D1 = 0
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // AvailMem(): D0 = total free before
        words.push(move_d0_to_d(2)); // D2 = total free before

        words.push(move_imm_to_d(0)); // D0 = byteSize
        words.push(0);
        words.push(256);
        words.push(move_imm_to_d(1)); // D1 = 0
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // AllocMem(256)

        words.push(move_imm_to_d(1)); // D1 = MEMF_LARGEST
        words.push((MEMF_LARGEST >> 16) as u16);
        words.push(MEMF_LARGEST as u16);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // AvailMem(MEMF_LARGEST)
        // D0 now holds the largest free block after allocating 256
        // bytes; D2 - D0 should be >= 256 (strictly less free space
        // available as one contiguous chunk than before the alloc).
        // sub.l D0,D2 ; move.l D2,D0
        words.push(0x9480); // sub.l D0,D2
        words.push(0x2002); // move.l D2,D0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert!(
            code >= 256,
            "AllocMem(256) should shrink the largest free block by at \
             least 256 bytes, got delta {code}"
        );
    }

    #[test]
    fn copy_mem_copies_bytes_from_source_to_dest() {
        let mut words = movea_exec_base_to_a6().to_vec();
        let source_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = source, patched below
        words.push(0);
        words.push(0);
        let dest_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = dest, patched below
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = size
        words.push(0);
        words.push(8);
        words.extend_from_slice(&jsr_disp16_a6(-624)); // CopyMem(a6)
        words.push(RTS);

        let source = b"COPYTEST";
        let source_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let dest_addr = source_addr + source.len() as u32 + 16;
        words[source_idx + 1] = (source_addr >> 16) as u16;
        words[source_idx + 2] = source_addr as u16;
        words[dest_idx + 1] = (dest_addr >> 16) as u16;
        words[dest_idx + 2] = dest_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for (i, &b) in source.iter().enumerate() {
            mem.write_u8(source_addr + i as u32, b);
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: dest_addr + source.len() as u32 + 4,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        for (i, &b) in source.iter().enumerate() {
            assert_eq!(rt.memory().read_u8(dest_addr + i as u32), b);
        }
    }

    #[test]
    fn copy_mem_propagates_uninit_shadow_state_without_reporting() {
        // Issue #232: CopyMem's value-copy must not trip
        // --sanitize-uninit on a half-filled source buffer, and the
        // destination must inherit Uninit (not be healed to Valid),
        // or a later genuine use of the copied-through tail would go
        // uncaught.
        let mut words = movea_exec_base_to_a6().to_vec();
        let source_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = source, patched below
        words.push(0);
        words.push(0);
        let dest_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = dest, patched below
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = size
        words.push(0);
        words.push(8);
        words.extend_from_slice(&jsr_disp16_a6(-624)); // CopyMem(a6)
        words.push(RTS);

        let source_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let dest_addr = source_addr + 32;
        words[source_idx + 1] = (source_addr >> 16) as u16;
        words[source_idx + 2] = source_addr as u16;
        words[dest_idx + 1] = (dest_addr >> 16) as u16;
        words[dest_idx + 2] = dest_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        // First 4 bytes of the source are written; the last 4 are
        // left Uninit, mirroring a half-filled realloc source.
        for i in 0..4u32 {
            mem.write_u8(source_addr + i, b'x');
        }
        mem.enable_sanitizer();
        mem.shadow_mut().unwrap().report_uninit = true;
        mem.shadow_mut().unwrap().mark_valid(source_addr, 4);
        mem.shadow_mut().unwrap().mark_uninit(source_addr + 4, 4);
        mem.shadow_mut().unwrap().mark_uninit(dest_addr, 8);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: dest_addr + 8,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        let shadow = rt.memory().shadow().expect("sanitizer was enabled above");
        assert_eq!(
            shadow.violation_count(),
            0,
            "CopyMem must not report a read of its Uninit source bytes"
        );
        assert_eq!(
            shadow.state(dest_addr),
            crate::sanitize::ShadowState::Valid,
            "the first 4 copied bytes were Valid at the source"
        );
        assert_eq!(
            shadow.state(dest_addr + 4),
            crate::sanitize::ShadowState::Uninit,
            "the last 4 copied bytes were Uninit at the source and must stay so"
        );
    }

    /// Test: `LibraryTable`'s dispatch accounting (issue #109) counts
    /// the CopyMem call and accumulates its `D0` byte size, and
    /// `Runtime::native_call_counts` reports both -- but only once a
    /// clock rate is configured, since the numbers exist to be read
    /// against a cycle count (same gating as
    /// `Runtime::emulated_cycles`).
    #[test]
    fn copy_mem_dispatch_is_counted_with_its_byte_size() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_a(0)); // A0 = source (0 is fine: counting test)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = dest
        words.push(0);
        words.push(0x100);
        words.push(move_imm_to_d(0)); // D0 = size
        words.push(0);
        words.push(40);
        words.extend_from_slice(&jsr_disp16_a6(-624)); // CopyMem(a6)
        words.extend_from_slice(&jsr_disp16_a6(-630)); // CopyMemQuick(a6), same D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut cpu = M68kCpu::new();
        cpu.set_clock_mhz(Some(25.0));
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        let (counts, copy_bytes) = rt
            .native_call_counts()
            .expect("a clock rate was configured, so counts must be reported");
        let copy_mem = counts
            .iter()
            .find(|(name, _)| name == "exec.library/CopyMem")
            .expect("CopyMem must appear in the dispatch counts");
        assert_eq!(copy_mem.1, 1, "CopyMem was called once");
        let quick = counts
            .iter()
            .find(|(name, _)| name == "exec.library/CopyMemQuick")
            .expect("CopyMemQuick must appear in the dispatch counts");
        assert_eq!(quick.1, 1, "CopyMemQuick was called once");
        assert_eq!(
            copy_bytes, 80,
            "both calls' D0 (40 bytes each) accumulate into the pair's shared total"
        );
    }

    /// Test: without a clock rate, `native_call_counts` is `None` --
    /// the counts still accumulate in the table (counting is
    /// unconditional), but there is no cycle count for them to qualify,
    /// so the accessor reports nothing, same as `emulated_cycles`.
    #[test]
    fn native_call_counts_is_none_without_a_clock_rate() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // AllocMem(a6)
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.native_call_counts(), None);
    }

    // --- CacheControl ---

    fn cache_control_program(cache_bits: u32, cache_mask: u32) -> Vec<u16> {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(0)); // D0 = cacheBits
        words.push((cache_bits >> 16) as u16);
        words.push(cache_bits as u16);
        words.push(move_imm_to_d(1)); // D1 = cacheMask
        words.push((cache_mask >> 16) as u16);
        words.push(cache_mask as u16);
        words.extend_from_slice(&jsr_disp16_a6(-648)); // CacheControl(a6)
        words.push(RTS);
        words
    }

    #[test]
    fn cache_control_reaches_the_68060s_cacr_so_movec_reads_back_what_it_reports() {
        // CacheControl(0, EnableI|EnableD) switches both caches off; a
        // guest that then reads CACR with `movec` (it runs in supervisor
        // mode here) must not still see EIC/EDC set. D0 returns as the
        // exit code, so it carries the whole register.
        use m68k::core::cpu::{CACR_060_EBC, CACR_060_EDC, CACR_060_EIC};
        let mut words = cache_control_program(0, 0x101);
        words.pop(); // the trailing RTS
        words.extend_from_slice(&[0x4E7A, 0x0002, RTS]); // movec cacr,d0 ; rts
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::with_config(m68k::CpuType::M68060, false),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.start_in_supervisor_mode(); // for the MOVEC
        let cacr = rt.run(&mut Vec::new(), None).expect("run should succeed") as u32;
        assert_eq!(cacr & (CACR_060_EIC | CACR_060_EDC), 0, "{cacr:#010x}");
        assert_ne!(cacr & CACR_060_EBC, 0, "CacheControl must not touch EBC");
    }

    #[test]
    fn cache_control_query_with_zero_mask_reports_the_default_without_changing_it() {
        let words = cache_control_program(0, 0);
        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32,
            crate::dispatch::CACHE_BITS_DEFAULT,
            "D0 should report the pre-call state"
        );
        assert_eq!(
            rt.memory().read_u32(CACHE_BITS_ADDR),
            crate::dispatch::CACHE_BITS_DEFAULT,
            "a zero mask must not change any bits"
        );
    }

    #[test]
    fn cache_control_sets_only_the_masked_bits() {
        // Clear CACRF_EnableI (bit 0) and CACRF_EnableD (bit 8), leaving
        // every other default bit untouched.
        let mask = 0x101;
        let words = cache_control_program(0, mask);
        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32,
            crate::dispatch::CACHE_BITS_DEFAULT,
            "D0 should still report the pre-call (old) state"
        );
        assert_eq!(
            rt.memory().read_u32(CACHE_BITS_ADDR),
            crate::dispatch::CACHE_BITS_DEFAULT & !mask,
            "only the masked bits should have cleared"
        );
    }

    #[test]
    fn cache_control_query_then_set_round_trips() {
        let query = cache_control_program(0, 0);
        let mut rt = runtime_with_program(&query);
        let mut out = Vec::new();
        let old = rt.run(&mut out, None).expect("run should succeed") as u32;

        // Set every bit the query reported, via an all-ones mask -- the
        // result should be unchanged from the default.
        let set_same = cache_control_program(old, 0xFFFF_FFFF);
        let mut rt2 = runtime_with_program(&set_same);
        let mut out2 = Vec::new();
        rt2.run(&mut out2, None).expect("run should succeed");
        assert_eq!(rt2.memory().read_u32(CACHE_BITS_ADDR), old);
    }

    // --- CacheClearU / CacheClearE ---

    #[test]
    fn cache_clear_u_takes_no_args_and_does_not_disturb_cache_control_state() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-636)); // CacheClearU(a6)
        words.push(RTS);
        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            rt.memory().read_u32(CACHE_BITS_ADDR),
            crate::dispatch::CACHE_BITS_DEFAULT,
            "CacheClearU takes no args and touches no state -- CacheControl's \
             bits must be untouched"
        );
    }

    #[test]
    fn cache_clear_u_invalidates_an_installed_icache_model() {
        // Without `--cache` (no `enable_icache` call -- every test
        // above this one never installs one), `invalidate_icache` has
        // nothing to do; this is the one that actually exercises issue
        // #148's wiring through a real dispatched library call.
        let mut words = movea_exec_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-636)); // CacheClearU(a6)
        words.push(RTS);
        let mut rt = runtime_with_program(&words);
        rt.memory_mut().enable_icache(16); // 4 lines of 4 bytes
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(
            rt.memory().icache_last_fetch_was_cached(),
            "warmed up before the call"
        );

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(
            !rt.memory().icache_last_fetch_was_cached(),
            "CacheClearU must have evicted it"
        );
    }

    /// Builds a `CacheClearE(0x12345678, 64, caches)` program.
    fn cache_clear_e_program(caches: u16) -> Vec<u16> {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_a(0)); // A0 = address (ignored)
        words.push(0x1234);
        words.push(0x5678);
        words.push(move_imm_to_d(0)); // D0 = length (ignored)
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = caches
        words.push(0);
        words.push(caches);
        words.extend_from_slice(&jsr_disp16_a6(-642)); // CacheClearE(a6)
        words.push(RTS);
        words
    }

    #[test]
    fn cache_clear_e_with_cacrf_clear_d_flushes_only_the_data_cache() {
        // CACRF_ClearD (1<<11) is what a guest issues after a DMA
        // transfer or a buffer rewrite. It must flush --mem-wait's
        // modeled data cache -- routing the data flush through
        // invalidate_icache would have missed this entirely -- and must
        // leave --cache's instruction-cache residency alone.
        let mut rt = runtime_with_program(&cache_clear_e_program(1 << 11));
        rt.memory_mut().enable_icache(16);
        rt.memory_mut().enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: 32.6,
                write_clocks: 9.2,
            },
        );
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        rt.memory_mut().count_read(0, 4);

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        rt.memory_mut().count_read(0, 4);
        let counts = rt
            .memory()
            .mem_timing_counts()
            .expect("--mem-wait model installed");
        let (fills, hits) = (counts.fills, counts.hits);
        assert_eq!(
            (fills, hits),
            (2, 0),
            "CACRF_ClearD must have flushed the data line, so this refills"
        );
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(
            rt.memory().icache_last_fetch_was_cached(),
            "CACRF_ClearD must not flush the instruction cache"
        );
    }

    #[test]
    fn cache_clear_e_with_cacrf_clear_i_leaves_the_data_cache_warm() {
        // The other half of the same separation: clearing the
        // instruction cache after building code must not throw away
        // data residency, which would silently change --clock-mhz
        // timings for a guest that asked correctly.
        let mut rt = runtime_with_program(&cache_clear_e_program(1 << 3));
        rt.memory_mut().enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: 32.6,
                write_clocks: 9.2,
            },
        );
        rt.memory_mut().count_read(0, 4);

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        rt.memory_mut().count_read(0, 4);
        let counts = rt
            .memory()
            .mem_timing_counts()
            .expect("--mem-wait model installed");
        let (fills, hits) = (counts.fills, counts.hits);
        assert_eq!(
            (fills, hits),
            (1, 1),
            "the data line must still be resident"
        );
    }

    #[test]
    fn cache_clear_u_flushes_both_caches() {
        // The unified clear, as on real hardware.
        let mut words = movea_exec_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-636)); // CacheClearU(a6)
        words.push(RTS);
        let mut rt = runtime_with_program(&words);
        rt.memory_mut().enable_icache(16);
        rt.memory_mut().enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: 32.6,
                write_clocks: 9.2,
            },
        );
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        rt.memory_mut().count_read(0, 4);

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        rt.memory_mut().count_read(0, 4);
        let fills = rt
            .memory()
            .mem_timing_counts()
            .expect("--mem-wait model installed")
            .fills;
        assert_eq!(fills, 2, "data cache flushed");
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(
            !rt.memory().icache_last_fetch_was_cached(),
            "instruction cache flushed"
        );
    }

    #[test]
    fn cache_clear_e_ignores_caches_bits_that_are_not_clear_requests() {
        // D1 = 3 (CACRF_EnableI | CACRF_FreezeI, neither of them a
        // clear request) must not invalidate anything -- only
        // CACRF_ClearI (1<<3) and CACRF_ClearD (1<<11) do, per
        // cache_clear_e_handler's doc.
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_a(0)); // A0 = address (ignored either way)
        words.push(0x1234);
        words.push(0x5678);
        words.push(move_imm_to_d(0)); // D0 = length (ignored either way)
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = caches: CACRF_EnableI|CACRF_FreezeI, not ClearI
        words.push(0);
        words.push(3);
        words.extend_from_slice(&jsr_disp16_a6(-642)); // CacheClearE(a6)
        words.push(RTS);
        let mut rt = runtime_with_program(&words);
        rt.memory_mut().enable_icache(16);
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(rt.memory().icache_last_fetch_was_cached());

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(
            rt.memory().read_u32(CACHE_BITS_ADDR),
            crate::dispatch::CACHE_BITS_DEFAULT,
            "CacheControl's bits must stay untouched by CacheClearE"
        );
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(
            rt.memory().icache_last_fetch_was_cached(),
            "D1 lacked CACRF_ClearI, so the model must still be warm"
        );
    }

    #[test]
    fn cache_clear_e_with_cacrf_clear_i_invalidates_the_icache_model() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_a(0)); // A0 = address (CacheClearE always-clears regardless)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = length (likewise ignored)
        words.push(0);
        words.push(64);
        words.push(move_imm_to_d(1)); // D1 = caches: CACRF_ClearI only
        words.push(0);
        words.push(CACRF_CLEAR_I as u16);
        words.extend_from_slice(&jsr_disp16_a6(-642)); // CacheClearE(a6)
        words.push(RTS);
        let mut rt = runtime_with_program(&words);
        rt.memory_mut().enable_icache(16);
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(rt.memory().icache_last_fetch_was_cached());

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        rt.memory_mut().icache_note_instruction_fetch(0, 2);
        assert!(
            !rt.memory().icache_last_fetch_was_cached(),
            "CACRF_ClearI must have evicted it"
        );
    }

    // --- CreatePool/DeletePool/AllocPooled/FreePooled ---

    #[test]
    fn pool_alloc_write_free_delete_round_trip() {
        // movea.l Dn,An -- every LVO's result arrives in D0, so this
        // shuffles it into whichever address register the *next* call
        // needs it in. The pool handle and block pointer are kept safe
        // in D3/D4 (untouched by any LVO's own D0 return value) for the
        // whole program, and copied into the needed address register
        // fresh before each call.
        fn movea_dn_to_an(src_d: u16, dst_a: u16) -> u16 {
            0x2040 | (dst_a << 9) | src_d
        }
        fn move_d0_to_dn(dst_d: u16) -> u16 {
            0x2000 | (dst_d << 9)
        }

        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(0)); // D0 = requirements = 0
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1)); // D1 = puddleSize (ignored)
        words.push(0);
        words.push(0x1000);
        words.push(move_imm_to_d(2)); // D2 = threshSize (ignored)
        words.push(0);
        words.push(0x800);
        words.extend_from_slice(&jsr_disp16_a6(-696)); // CreatePool(a6) -> D0
        words.push(move_d0_to_dn(3)); // D3 = pool handle (kept safe)

        words.push(movea_dn_to_an(3, 0)); // A0 = pool handle
        words.push(move_imm_to_d(0)); // D0 = size
        words.push(0);
        words.push(16);
        words.extend_from_slice(&jsr_disp16_a6(-708)); // AllocPooled(a6) -> D0
        words.push(move_d0_to_dn(4)); // D4 = allocated block (kept safe)

        // Write a marker byte, so we can prove the block is real,
        // writable guest memory, not just a bookkeeping fiction.
        words.push(movea_dn_to_an(4, 2)); // A2 = block
        words.push(0x1140); // move.b #0x42,(a2)
        words.push(0x0042);

        // FreePooled(A0=pool, A1=block, D0=size)
        words.push(movea_dn_to_an(3, 0)); // A0 = pool handle
        words.push(movea_dn_to_an(4, 1)); // A1 = block
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(16);
        words.extend_from_slice(&jsr_disp16_a6(-714)); // FreePooled(a6)

        words.push(movea_dn_to_an(3, 0)); // A0 = pool handle
        words.extend_from_slice(&jsr_disp16_a6(-702)); // DeletePool(a6)
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None);
        assert!(code.is_ok(), "run should succeed: {code:?}");
    }

    #[test]
    fn alloc_pooled_zero_size_returns_null() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(0)); // D0 = requirements
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1)); // D1 = puddleSize
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(2)); // D2 = threshSize
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-696)); // CreatePool(a6) -> D0
        words.push(move_d0_to_a(0)); // A0 = pool handle
        words.push(move_imm_to_d(0)); // D0 = 0
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-708)); // AllocPooled(a6) -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "AllocPooled(0) should return NULL");
    }

    #[test]
    fn free_pooled_size_mismatch_is_a_loud_error() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(2));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-696)); // CreatePool(a6) -> D0
        words.push(move_d0_to_a(0)); // A0 = pool handle
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(16);
        words.extend_from_slice(&jsr_disp16_a6(-708)); // AllocPooled(a6, 16) -> D0
        words.push(move_d0_to_a(1)); // A1 = block
        // FreePooled with the WRONG size (8, not 16).
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(8);
        words.extend_from_slice(&jsr_disp16_a6(-714)); // FreePooled(a6)
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("size mismatch"),
            "unexpected message: {message}"
        );
    }

    /// `AllocPooled` of a handle `CreatePool` never made, or one `DeletePool`
    /// freed, is a loud failure, not an allocation with whatever flags the
    /// first longword there happens to hold.
    #[test]
    fn alloc_pooled_of_a_stale_pool_is_a_loud_error() {
        let mut words = movea_exec_base_to_a6().to_vec();
        for reg in 0..3 {
            words.push(move_imm_to_d(reg));
            words.push(0);
            words.push(0);
        }
        words.extend_from_slice(&jsr_disp16_a6(-696)); // CreatePool -> D0
        words.push(move_d0_to_a(0)); // A0 = pool handle
        words.push(move_d0_to_a(2)); // A2 = the same, kept
        words.extend_from_slice(&jsr_disp16_a6(-702)); // DeletePool(a6)
        words.push(0x204A); // movea.l a2,a0
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(16);
        words.extend_from_slice(&jsr_disp16_a6(-708)); // AllocPooled(a6, 16)
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let err = rt.run(&mut Vec::new(), None).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("not a pool CreatePool returned"),
            "unexpected message: {message}"
        );
    }

    // --- AllocEntry / FreeEntry ---

    /// Writes a caller-style `struct MemList` template at `addr`: a
    /// zeroed `Node`, `ml_NumEntries`, then one `(me_Reqs, me_Length)`
    /// pair per entry -- exactly the shape `exec.doc`'s own `AllocEntry`
    /// example builds with `DC.W`/`DC.L`.
    fn write_memlist_template(mem: &mut FlatMemory, addr: u32, entries: &[(u32, u32)]) {
        for off in 0..ML_FIRST_ENTRY_OFFSET {
            mem.write_u8(addr + off, 0);
        }
        mem.write_u16(addr + ML_NUMENTRIES_OFFSET, entries.len() as u16);
        for (i, &(reqs, length)) in entries.iter().enumerate() {
            let e = addr + ML_FIRST_ENTRY_OFFSET + (i as u32) * MEMENTRY_SIZE;
            mem.write_u32(e, reqs);
            mem.write_u32(e + 4, length);
        }
    }

    /// Builds a runtime around `words` (a full program, A6 fixup
    /// included) with a `MemList` template written just past it,
    /// patching the `move_imm_to_a(0)` placeholder at `a0_idx` (the
    /// index of the opcode word itself) to point at the template.
    /// Returns the runtime and the template's address.
    fn alloc_entry_program(
        mut words: Vec<u16>,
        a0_idx: usize,
        entries: &[(u32, u32)],
    ) -> (Runtime<M68kCpu>, u32) {
        let ml_addr = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        words[a0_idx + 1] = (ml_addr >> 16) as u16;
        words[a0_idx + 2] = ml_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_memlist_template(&mut mem, ml_addr, entries);
        let load_end =
            ml_addr + ML_FIRST_ENTRY_OFFSET + (entries.len() as u32) * MEMENTRY_SIZE + 16;
        let rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        (rt, ml_addr)
    }

    #[test]
    fn alloc_entry_allocates_every_entry_and_preserves_lengths() {
        // Three entries of different sizes and requirements, as
        // exec.doc's own example mixes them -- the middle one asks for
        // MEMF_CLEAR and must come back zeroed.
        let entries = [(0u32, 10u32), (MEMF_CLEAR, 32), (MEMF_PUBLIC, 4)];
        let mut words = movea_exec_base_to_a6().to_vec();
        let a0_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = template, patched by the helper
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6)
        words.push(RTS);

        let (mut rt, ml_addr) = alloc_entry_program(words, a0_idx, &entries);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let list = code as u32;
        assert_eq!(
            list & ALLOCENTRY_FAILURE_BIT,
            0,
            "bit 31 clear means success, got {list:#010x}"
        );
        assert_ne!(list, 0, "AllocEntry should return a new MemList");
        assert_ne!(
            list, ml_addr,
            "the result is a NEW MemList, not the template"
        );

        let mem = rt.memory();
        assert_eq!(mem.read_u16(list + ML_NUMENTRIES_OFFSET), 3);
        let mut addrs = Vec::new();
        for (i, &(_, length)) in entries.iter().enumerate() {
            let e = list + ML_FIRST_ENTRY_OFFSET + (i as u32) * MEMENTRY_SIZE;
            let addr = mem.read_u32(e);
            assert_ne!(addr, 0, "entry {i}'s me_Addr should hold a real block");
            assert_eq!(
                mem.read_u32(e + 4),
                length,
                "entry {i}'s me_Length must be preserved"
            );
            assert!(
                !addrs.contains(&addr),
                "entry {i}'s block must be distinct from the others"
            );
            addrs.push(addr);
        }
        // The MEMF_CLEAR entry's block reads as zeros.
        for off in 0..32u32 {
            assert_eq!(
                mem.read_u8(addrs[1] + off),
                0,
                "MEMF_CLEAR applies per entry"
            );
        }
    }

    #[test]
    fn alloc_entry_failure_returns_the_failed_entrys_requirements_with_bit_31() {
        // The second entry is far bigger than the whole 128 KiB test
        // address space, so its allocation fails -- exec.doc: "the
        // requirements of the allocation that failed is returned and
        // bit 31 is set".
        let entries = [(0u32, 16u32), (MEMF_PUBLIC, 0x0100_0000)];
        let mut words = movea_exec_base_to_a6().to_vec();
        let a0_idx = words.len();
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6)
        words.push(RTS);

        let (mut rt, _) = alloc_entry_program(words, a0_idx, &entries);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32,
            ALLOCENTRY_FAILURE_BIT | MEMF_PUBLIC,
            "D0 must be the failed entry's requirements with bit 31 set"
        );
    }

    /// Issue #332: an entry's `me_Reqs` picks its memory kind like
    /// `AllocMem`'s requirements. The 128 KiB test machine is all chip
    /// RAM, so a `MEMF_FAST` entry has no memory to come from and the
    /// whole call fails with that entry's requirements (it used to
    /// succeed, ignoring the flag).
    #[test]
    fn alloc_entry_honours_each_entrys_memory_kind() {
        let entries = [(0u32, 16u32), (MEMF_FAST, 16)];
        let mut words = movea_exec_base_to_a6().to_vec();
        let a0_idx = words.len();
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6)
        words.push(RTS);

        let (mut rt, _) = alloc_entry_program(words, a0_idx, &entries);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, ALLOCENTRY_FAILURE_BIT | MEMF_FAST);
    }

    #[test]
    fn alloc_entry_failure_backs_out_the_blocks_already_allocated() {
        // The documented V1.x behavior ("fails to back out fully") was
        // fixed by SetPatch and is ROM behavior on this runtime's KS
        // 3.1 target -- so the first entry's block, allocated before
        // the second entry fails, must be freed, and AvailMem must
        // report the same total free space after the call as before it.
        let entries = [(0u32, 64u32), (MEMF_PUBLIC, 0x0100_0000)];
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(1)); // D1 = 0 (plain total query)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // AvailMem(a6)
        words.push(move_d0_to_d(2)); // D2 = total free before
        let a0_idx = words.len();
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6) -- fails
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // AvailMem(a6)
        words.push(0x9480); // sub.l D0,D2
        words.push(0x2002); // move.l D2,D0 -- exit code = before - after
        words.push(RTS);

        let (mut rt, _) = alloc_entry_program(words, a0_idx, &entries);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "a failed AllocEntry must leak nothing -- free space delta {code}"
        );
    }

    #[test]
    fn alloc_entry_then_free_entry_round_trips_the_heap() {
        let entries = [(0u32, 24u32), (MEMF_CLEAR, 100)];
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(1)); // D1 = 0
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // AvailMem(a6)
        words.push(move_d0_to_d(2)); // D2 = total free before
        let a0_idx = words.len();
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6)
        // A failed AllocEntry here would hand FreeEntry a bit-31 error
        // code as its MemList, which fails the run loudly -- so this
        // test can't silently "pass" on an allocation failure.
        words.push(move_d0_to_a(0)); // A0 = the new MemList
        words.extend_from_slice(&jsr_disp16_a6(-228)); // FreeEntry(a6)
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // AvailMem(a6)
        words.push(0x9480); // sub.l D0,D2
        words.push(0x2002); // move.l D2,D0 -- exit code = before - after
        words.push(RTS);

        let (mut rt, _) = alloc_entry_program(words, a0_idx, &entries);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "FreeEntry must return every block AND the MemList itself -- \
             free space delta {code}"
        );
    }

    #[test]
    fn alloc_entry_blocks_get_redzones_and_uninit_marking_under_sanitize() {
        // Each block AllocEntry hands out is a guest-visible allocation
        // exactly like an AllocMem result, so --sanitize must treat it
        // the same: data uninitialised (no MEMF_CLEAR here), alignment
        // slack past the requested 10 bytes unaddressable -- and none
        // of the handler's own writes reported as violations.
        let entries = [(0u32, 10u32)];
        let mut words = movea_exec_base_to_a6().to_vec();
        let a0_idx = words.len();
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6)
        words.push(RTS);

        let (mut rt, _) = alloc_entry_program(words, a0_idx, &entries);
        rt.memory_mut().enable_sanitizer();
        rt.enable_heap_sanitizer();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let list = code as u32;
        assert_eq!(list & ALLOCENTRY_FAILURE_BIT, 0);

        let addr = rt.memory().read_u32(list + ML_FIRST_ENTRY_OFFSET);
        let shadow = rt.memory().shadow().expect("sanitizer was enabled above");
        assert_eq!(
            shadow.violation_count(),
            0,
            "the handler's own writes are clean"
        );
        assert_eq!(
            shadow.state(addr),
            crate::sanitize::ShadowState::Uninit,
            "a non-MEMF_CLEAR entry's bytes start uninitialised"
        );
        assert_eq!(
            shadow.state(addr + 10),
            crate::sanitize::ShadowState::Unaddressable,
            "the alignment slack past the requested 10 bytes is poisoned"
        );
    }

    #[test]
    fn a_freed_entry_block_reports_use_after_free() {
        let entries = [(0u32, 16u32)];
        let mut words = movea_exec_base_to_a6().to_vec();
        let a0_idx = words.len();
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // AllocEntry(a6) -> D0 = list
        words.push(move_d0_to_d(3)); // D3 = list (kept safe)
        words.push(move_d0_to_a(0)); // A0 = list
        words.push(0x2428); // move.l 16(a0),d2 -- D2 = entry 0's me_Addr
        words.push(ML_FIRST_ENTRY_OFFSET as u16);
        words.push(0x2043); // movea.l d3,a0 -- A0 = list, fresh (A0 is scratch)
        words.extend_from_slice(&jsr_disp16_a6(-228)); // FreeEntry(a6)
        words.push(0x2242); // movea.l d2,a1 -- the now-dangling block
        words.push(0x12bc); // move.b #1,(a1) -- use after free
        words.push(0x0001);
        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        let (mut rt, _) = alloc_entry_program(words, a0_idx, &entries);
        rt.memory_mut().enable_sanitizer();
        rt.enable_heap_sanitizer();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        let shadow = rt.memory().shadow().expect("sanitizer was enabled above");
        assert_eq!(
            shadow.violation_count(),
            1,
            "writing into a block FreeEntry freed must be reported"
        );
        let violation = &shadow.violations()[0];
        assert_eq!(violation.kind, crate::sanitize::ViolationKind::InvalidWrite);
        assert_eq!(violation.reason, Some(crate::sanitize::PoisonReason::Freed));
    }

    #[test]
    fn copy_mem_with_a_length_outside_guest_memory_fails_loudly_361() {
        // CopyMem(src, dst, 0xFFFFFFFF) used to reserve 4 GiB on the host
        // and spin through billions of peeks.
        let mut words = Vec::new();
        words.extend_from_slice(&[move_imm_to_a(0), 0, 0x1000]);
        words.extend_from_slice(&[move_imm_to_a(1), 0, 0x2000]);
        words.extend_from_slice(&[move_imm_to_d(0), 0xFFFF, 0xFFFF]);
        words.extend_from_slice(&jsr_disp16_a6(-624)); // CopyMem
        words.push(RTS);
        let mut rt = program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err().to_string();
        assert!(err.contains("outside guest memory"), "{err}");
    }

    /// Runs `AllocVec(size)` and returns the `ptr[-1]` header it left.
    fn alloc_vec_header(size: u32) -> (u32, u32) {
        let mut words = Vec::new();
        words.push(move_imm_to_d(0));
        words.push((size >> 16) as u16);
        words.push(size as u16);
        words.push(move_imm_to_d(1)); // D1 = 0: no flags
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-684)); // AllocVec
        words.push(RTS);
        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed") as u32;
        (code, rt.memory().read_u32(code - 4))
    }

    #[test]
    fn alloc_vec_header_is_the_unrounded_size_plus_four_360() {
        // Measured on real Kickstart 3.1 (r40.68) via Copperline.
        for (size, header) in [(1, 5), (4, 8), (5, 9), (10, 14), (13, 17), (40, 44)] {
            let (ptr, got) = alloc_vec_header(size);
            assert_eq!(got, header, "AllocVec({size}) header");
            assert_eq!(ptr % 8, 4, "AllocVec({size}) is 4 mod 8");
        }
    }

    // --- AllocAbs (-204) ---

    /// A free spot in the guest heap well clear of the program and the
    /// runtime's own early allocations.
    const ABS_AT: u32 = 0xC000;

    /// `move.l #n,d0`, `move.l #loc,a1`, `jsr AllocAbs(a6)`.
    fn alloc_abs_call(words: &mut Vec<u16>, size: u32, location: u32) {
        words.extend_from_slice(&[
            move_imm_to_d(0),
            (size >> 16) as u16,
            size as u16,
            move_imm_to_a(1),
            (location >> 16) as u16,
            location as u16,
        ]);
        words.extend_from_slice(&jsr_disp16_a6(-204));
    }

    fn run_alloc_abs(build: impl Fn(&mut Vec<u16>)) -> u32 {
        let mut words = Vec::new();
        build(&mut words);
        words.push(RTS);
        let mut rt = program(&words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed") as u32
    }

    #[test]
    fn alloc_abs_returns_the_requested_free_address() {
        assert_eq!(run_alloc_abs(|w| alloc_abs_call(w, 0x100, ABS_AT)), ABS_AT);
    }

    /// The location is cut back to an 8-byte boundary and the size grown
    /// by what was cut, so the block still holds the requested range
    /// (`exec.doc`): 0x10 bytes at +4 becomes 0x18 bytes at +0, and the
    /// next 8-aligned address after that is still free.
    #[test]
    fn alloc_abs_truncates_an_unaligned_location_and_covers_the_range() {
        assert_eq!(
            run_alloc_abs(|w| alloc_abs_call(w, 0x10, ABS_AT + 4)),
            ABS_AT
        );
        // 0x10 bytes at +4 reach +0x14, so a claim starting at +0x10
        // collides with that block, while +0x18 is free.
        assert_eq!(
            run_alloc_abs(|w| {
                alloc_abs_call(w, 0x10, ABS_AT + 4);
                alloc_abs_call(w, 8, ABS_AT + 0x10);
            }),
            0
        );
        assert_eq!(
            run_alloc_abs(|w| {
                alloc_abs_call(w, 0x10, ABS_AT + 4);
                alloc_abs_call(w, 8, ABS_AT + 0x18);
            }),
            ABS_AT + 0x18
        );
    }

    #[test]
    fn alloc_abs_of_memory_in_use_or_nothing_is_null() {
        // Already claimed.
        assert_eq!(
            run_alloc_abs(|w| {
                alloc_abs_call(w, 0x100, ABS_AT);
                alloc_abs_call(w, 0x10, ABS_AT + 0x40);
            }),
            0
        );
        // Zero bytes, outside any memory, and across the end of the heap.
        assert_eq!(run_alloc_abs(|w| alloc_abs_call(w, 0, ABS_AT)), 0);
        assert_eq!(run_alloc_abs(|w| alloc_abs_call(w, 0x100, 0x40_0000)), 0);
        assert_eq!(run_alloc_abs(|w| alloc_abs_call(w, 0x100, 0x1_FFF0)), 0);
    }

    /// What `AllocAbs` returns is a normal block: `FreeMem` takes it back
    /// (with the size the caller asked for), after which the same range
    /// can be claimed again.
    /// A block made at an unaligned location is freed with that location
    /// and size, as on exec (whose `Deallocate` cuts the address back and
    /// grows the size the same way): the whole 8-aligned block is free
    /// again afterwards.
    #[test]
    fn freemem_of_an_unaligned_alloc_abs_location_frees_its_block() {
        assert_eq!(
            run_alloc_abs(|w| {
                alloc_abs_call(w, 0x10, ABS_AT + 4);
                w.extend_from_slice(&[
                    move_imm_to_a(1),
                    ((ABS_AT + 4) >> 16) as u16,
                    (ABS_AT + 4) as u16,
                    move_imm_to_d(0),
                    0,
                    0x10,
                ]);
                w.extend_from_slice(&jsr_disp16_a6(-210)); // FreeMem(location, size)
                alloc_abs_call(w, 0x18, ABS_AT);
            }),
            ABS_AT
        );
    }

    #[test]
    fn alloc_abs_memory_can_be_freed_and_claimed_again() {
        assert_eq!(
            run_alloc_abs(|w| {
                alloc_abs_call(w, 0x100, ABS_AT);
                w.push(move_d0_to_a(1)); // A1 = the block
                w.extend_from_slice(&[move_imm_to_d(0), 0, 0x100]);
                w.extend_from_slice(&jsr_disp16_a6(-210)); // FreeMem
                alloc_abs_call(w, 0x100, ABS_AT);
            }),
            ABS_AT
        );
    }
}
