//! A shadow-memory sanitizer for the guest address space (issue #65).
//!
//! # What this is for
//!
//! `volamos` today faithfully emulates AmigaOS's own memory model: any
//! guest address is readable and writable, out-of-range accesses read
//! as `0`/are silently dropped (see
//! [`crate::memory::AddressSpace`]'s doc), and nothing stops a guest
//! program from reading memory it never allocated, writing past the end
//! of a block it did allocate, or reading a buffer before anything
//! initialized it. That total, never-fails behavior is exactly right
//! for faithfully *running* real AmigaOS binaries (a real Amiga has no
//! MMU-backed guard pages either, for the CPU models this runtime
//! targets), but it means a guest heap-corruption bug that a real
//! ASan/Valgrind-style tool would catch immediately instead corrupts
//! some other unrelated structure silently, and only crashes (if at
//! all) far away from the real bug.
//!
//! [`ShadowMap`] adds an opt-in (`--sanitize`, off by default) detector
//! bolted onto the existing, unconditionally-total access path: one
//! shadow byte per guest byte records whether that byte is currently
//! [`Valid`](ShadowState::Valid), [`Uninit`](ShadowState::Uninit)
//! (allocated but never written), or
//! [`Unaddressable`](ShadowState::Unaddressable) (a heap redzone, a
//! freed block, or space below the current stack pointer). Whoever owns
//! allocation bookkeeping (the guest heap allocator, stack-pointer
//! tracking, etc.) calls [`ShadowMap::mark_valid`]/
//! [`ShadowMap::mark_uninit`]/[`ShadowMap::mark_unaddressable`] to keep
//! the shadow map in sync with what's actually live; [`crate::memory`]'s
//! access path (`read_u8`/`write_u8`/the multi-byte fast paths) consults
//! it on every access and calls [`ShadowMap::record`] when it finds
//! something wrong.
//!
//! # Why the default state is `Valid`, not `Unaddressable`
//!
//! It would seem safer for a byte nobody has explicitly claimed to be
//! flagged as suspect by default. In practice that's backwards for this
//! runtime: the loaded program image, the trap table, the fake
//! `ExecBase`/library bases, and every other host-written guest
//! structure are written directly through [`crate::memory::AddressSpace`]
//! *before* (and often entirely outside of) any allocation-tracking
//! codepath -- there is no "malloc call" moment for any of that. If the
//! default were `Unaddressable` or `Uninit`, every single one of those
//! writes and the guest's very first instruction fetch would report a
//! violation, drowning the one real bug a run might contain in
//! thousands of false positives. So the whole address space starts
//! `Valid`, and only regions someone *deliberately* poisons (heap
//! redzones around a real allocation, a block that's been freed, or the
//! guard region below the guest stack pointer) are ever anything else.
//! This means [`ShadowMap`] can only ever catch violations against
//! *tracked* allocations -- it's a detector for the bugs the tracking
//! layer knows to poison around, not a general "was this byte ever
//! written" prover.
//!
//! # Why violations, not `Result`s or panics
//!
//! [`crate::memory::AddressSpace::read_u8`]/`write_u8` have no error
//! channel (see that trait's own "total, never-fails" doc) and no idea
//! what guest instruction is making the access -- threading a
//! `Result` through every access on the hottest path in the whole
//! emulator, or panicking the whole process the first time a guest
//! bug trips a redzone, would both make the detector far less useful
//! than a single run that finishes and reports *everything* it saw
//! wrong. So violations are appended to a capped, deduplicated log
//! instead (see [`Violation`]/[`ShadowMap::record`]/[`ShadowMap::report`]).
//!
//! # PC attribution
//!
//! The access path itself has no way to know which guest instruction
//! (or host-side library call) is responsible for the access it's
//! checking -- that context lives in the CPU run loop and the library
//! dispatcher, several calls up the stack. Rather than thread a PC
//! parameter through every `AddressSpace` method (which would break the
//! trait for every other implementor and caller), [`ShadowMap::
//! set_current_pc`] lets the run loop publish "this is the PC I'm about
//! to execute" once per step/batch, and [`ShadowMap::record`] just
//! stamps whatever was last published. This means a violation caused by
//! a *host-side* library handler (e.g. a syscall implementation writing
//! a guest output buffer) is attributed to the PC of the `TRAP`/A-line
//! instruction that invoked the library call -- which is exactly the
//! useful thing to report, since that's the guest instruction a
//! developer would actually want to look at.

//! # Stack-pointer tracking (increment 2)
//!
//! Everything below the guest stack pointer is dead: a real Amiga has no
//! guard page there either, but AmigaOS convention (like every m68k
//! stack-based ABI) treats it as unreserved, so a read or write there
//! means a program is reusing a frame it already released, or has
//! overrun its stack downward. [`ShadowMap::begin_stack_tracking`]/
//! [`ShadowMap::update_stack_pointer`] keep `[stack_base, sp)` poisoned
//! as [`PoisonReason::BelowStackPointer`] as the guest runs.
//!
//! The update is deliberately **incremental**: it is called once per
//! instruction by the run loop, so re-poisoning the whole tracked region
//! on every call (as a naive "poison `[stack_base, sp)` from scratch"
//! implementation would) turns an O(1) per-instruction operation into an
//! O(stack size) one, which would make `--sanitize` unusably slow on any
//! program that isn't trivial. Instead only the delta between the last
//! seen SP and the new one is touched: growth (`sp` decreased) promotes
//! the newly-exposed bytes to [`ShadowState::Uninit`] rather than
//! [`ShadowState::Valid`] -- this is deliberate, not an oversight, since
//! it means a later increment gets uninitialized-stack-read detection
//! for free, and (once [`ShadowMap::report_uninit`] is on -- see issue
//! #68) it lets a `RTS`/data read reach genuinely-never-written stack
//! slots. Shrinkage (`sp` increased) marks the newly-released bytes
//! [`PoisonReason::BelowStackPointer`]. An unchanged SP -- by far the
//! most common case, since most instructions don't touch A7 at all --
//! does no work beyond the one comparison that detects this.
//!
//! **Growth promotes only bytes that are still `Unaddressable`; it never
//! touches a byte that's already `Valid`.** This looks like it should be
//! a blanket `mark_uninit(sp, old_sp - sp)` over the whole delta -- an
//! earlier version of this code was exactly that, and it is a real bug,
//! latent and undetected until issue #68 turned `report_uninit` on for
//! the first time against real binaries (109,204 raw reports against
//! pLhA, almost all of them this). The reason a blanket mark is wrong is
//! an ordering fact about m68k, not a corner case: **a push writes as it
//! decrements.** `move.l d0,-(sp)` (and `MOVEM`/`LINK`/`JSR`) move `A7`
//! *and* store to the new address in the same instruction, and
//! [`ShadowMap::check_write`] -- called from the memory write path that
//! executes that store -- already promoted that byte from
//! `Unaddressable` (or `Uninit`) to [`ShadowState::Valid`] before
//! [`Self::update_stack_pointer`] is ever told the SP moved (see
//! [`Self::check_write_byte`]). So by the time growth is observed here,
//! the bytes right at the new SP are typically not "newly-exposed
//! garbage" at all -- they're the value the very instruction that moved
//! SP just wrote. A blanket mark clobbers that `Valid` state back to
//! `Uninit`, so the pushed value is retroactively treated as never
//! written, and the next ordinary read of it (the matching `RTS`, or any
//! later `MOVEM`-style restore) reports a false [`ViolationKind::
//! UninitRead`]. A byte in the delta that is *still* `Unaddressable`,
//! by contrast, is genuine: either this instruction didn't write every
//! byte it exposed (e.g. a `sub.l #N,sp` stack-frame reservation with no
//! store at all), or it's a previously-popped frame's stale contents
//! that a real, uninitialized read should catch. So only those bytes are
//! promoted; see [`Self::promote_unaddressable_to_uninit`].
//!
//! The tricky part is that the SP can legitimately leave the tracked
//! region entirely: `exec.library`'s `StackSwap` (see `exectask.rs`)
//! hands a task a completely different stack with its own
//! `tc_SPLower`/`tc_SPUpper` bounds, and supervisor mode runs on a
//! separate supervisor stack pointer. Neither of those is a bug, so
//! when a new SP falls outside `[stack_base, stack_top]`,
//! [`ShadowMap::update_stack_pointer`] stops tracking -- it doesn't
//! poison some huge bogus range trying to reach the new SP, and it
//! doesn't panic.
//!
//! It used to *also* not report or clean up anything at all, on the
//! theory that "no claims" is strictly better than "wrong claims" while
//! we have no reliable way to know what happens to the abandoned
//! region. That theory was only half right: doing nothing does avoid
//! inventing new claims, but it leaves the *old* ones -- the
//! [`PoisonReason::BelowStackPointer`] poison already written over
//! `[stack_base, sp)` -- sitting in the shadow map indefinitely. That
//! memory doesn't stop existing just because tracking looked away, and
//! once some *other* stack happens to reuse the same guest addresses
//! (which a heap-allocated `StackSwap` stack routinely does, since it
//! comes from the same `AllocMem` pool as everything else), every
//! ordinary access to it reports a violation against poison that no
//! longer describes anything real. This is exactly what running the
//! real SAS/C `sc` compiler under `--sanitize` hit: `sc` calls
//! `StackSwap` onto its own larger heap-allocated stack and back, and
//! the moment it did, plain reads and writes on that heap-allocated
//! stack came back as "invalid access (below stack pointer)" -- stale
//! poison from the *original* stack, landmining an address it no longer
//! had anything to do with.
//!
//! So suspending now also **cleans up**: [`Self::update_stack_pointer`]
//! clears the stale poison back to [`ShadowState::Valid`] over the
//! *entire* previously-tracked region and empties the shadow call stack
//! (see the next section) before setting `sp` to `None`. Neither action
//! requires knowing anything about what will happen to that memory next
//! -- retracting a claim is always safe, unlike inventing one, so this
//! doesn't reintroduce the false-positive risk the original
//! do-nothing design was guarding against. Tracking resumes the next
//! time the SP is observed back inside `[stack_base, stack_top]`; unlike
//! the old behavior of silently adopting the new SP with **no shadow-map
//! mutation at all** (which left detection quietly off for the rest of
//! the run for any task that ever left its stack region even once),
//! resumption now re-poisons `[stack_base, sp)` exactly as
//! [`Self::begin_stack_tracking`] would, so a below-SP access after
//! resuming is caught again instead of staying invisible.
//!
//! `exec.library`'s `StackSwap` handler doesn't rely on this generic
//! suspend-then-resume path at all, though: `exectask.rs`'s
//! `stack_swap_handler` calls [`Self::reset_stack_tracking`] directly,
//! right after completing the swap, because a *known*, atomic stack
//! switch shouldn't have to wait for [`Self::update_stack_pointer`] to
//! eventually notice the SP is somewhere new on some later instruction
//! -- see that method's own doc for why the two paths, despite ending
//! up in a similar place, are worth keeping separate.
//!
//! Every range this machinery ever poisons is a subset of `[stack_base,
//! stack_top]` by construction (both the old and new SP are checked to
//! lie in that range before a delta is computed at all), and
//! [`ShadowMap::mark_uninit`]/[`ShadowMap::mark_unaddressable`] clamp to
//! the map's own bounds regardless (see [`ShadowMap::clamp_range`]), so
//! there's no path by which a stray delta -- however large -- can mark
//! an absurd range or panic.
//!
//! # The shadow call stack (increment 2)
//!
//! Heap redzones and stack-underflow detection catch corruption near
//! the *data* a guest program manipulates; they say nothing about a
//! guest bug that overwrites its own return address (a classic stack
//! buffer overflow). [`ShadowMap::record_call`]/[`ShadowMap::
//! check_return`] add exactly that check -- something even Valgrind's
//! memcheck doesn't offer, since it has no notion of "this stack slot
//! holds a return address" at all.
//!
//! The state (a small bounded stack of `(slot address, expected return
//! address)` pairs) lives directly on [`ShadowMap`] rather than in a
//! separate top-level type, for the same reason the shadow bytes and
//! the stack-pointer tracking do: the run loop already threads a
//! `&mut ShadowMap` through call/return handling for the stack-pointer
//! update, and a second free-standing type would just be more state for
//! `backend.rs`/`dispatch.rs` to carry around and keep in sync for no
//! benefit -- there's exactly one shadow-call-stack per guest run, same
//! as there's exactly one shadow byte map.
//!
//! **The reconciliation rule is the important part of this design, not
//! the happy path**, because a m68k program has several completely
//! legitimate ways to make a return address slot disappear without ever
//! executing a matching `RTS`:
//!
//! - `longjmp`-style non-local unwinding, which restores a saved SP and
//!   simply abandons every frame between it and the current one.
//! - A handler that manually pops its own return address off the stack
//!   (`addq.l #4,sp` before falling through, etc).
//! - volamos's own library-call mechanism: [`crate::dispatch`] resolves
//!   a `JSR`-to-a-library-vector itself and performs the `RTS` in host
//!   code -- it pops the return address the guest's `JSR` pushed and
//!   resumes there directly, without ever executing a real `RTS`
//!   instruction that could ask this module to check anything.
//!
//! So before every check, recorded frames are reconciled against the
//! *current* SP: any frame whose slot address is below the current SP
//! has, by definition, already had its stack space reclaimed (see the
//! stack-pointer tracking section above -- "below SP" is exactly the
//! region that tracking treats as dead), regardless of *how* that
//! happened, and is discarded without comment. Only after that
//! reconciliation does [`ShadowMap::check_return`] look at what's left:
//!
//! - If the top recorded frame's slot address is exactly the current
//!   SP, this `RTS` is popping that frame's return address, so the
//!   value actually found there is compared against what was recorded.
//!   A mismatch is genuine corruption -- something overwrote that stack
//!   slot after the call but before the return -- and is reported with
//!   both the expected and the actual address, deliberately the two
//!   most useful numbers such a report can contain.
//! - If no recorded frame's slot matches the current SP (including the
//!   case where there's no frame at all), **nothing is reported**. This
//!   is not a gap in coverage, it's required correctness: `move.l
//!   #target,-(sp)` followed by `rts` is a common, entirely legitimate
//!   m68k idiom for a computed jump that was never a "call" in the
//!   first place, and volamos itself arranges a return address at
//!   process startup that no `JSR` ever pushed -- so the very first
//!   `RTS` a guest program executes is *guaranteed* to have no matching
//!   frame. Reporting on a non-match would make every single guest
//!   program's first instruction sequence a false positive.
//!
//! There's one more way a recorded frame can become permanently
//! unreachable that this SP-based reconciliation can't catch on its
//! own, because it isn't a matter of the *current* SP moving past a
//! slot: `StackSwap` (see `exectask.rs`) hands the task a completely
//! different stack, so a frame recorded while running on the *old*
//! stack has a `slot_sp` that has nothing to do with the *new* stack's
//! address range at all. Reconciliation only ever compares recorded
//! slots against the current SP, so a stale cross-stack frame simply
//! sits in the log -- right up until the new stack happens to reuse the
//! very same guest address for one of its own calls (unremarkable for
//! two heap-allocated `StackSwap` stacks drawn from the same pool).
//! At that point [`Self::check_return`] finds a slot-address match and
//! compares the *new* stack's actual return address against the *old*
//! stack's recorded one -- a spurious [`ViolationKind::
//! ReturnAddressCorrupted`] for two calls that share nothing but a
//! coincidentally-reused address. This isn't hypothetical: it's exactly
//! what the real SAS/C `sc` compiler triggered under `--sanitize` (see
//! the "stack-pointer tracking" doc above for the matching below-SP
//! half of the same `StackSwap` bug). It's a different failure mode
//! from `fixtures/stacktest`'s `pushret` case above -- that one is
//! about *never* recording a frame for a computed jump in the first
//! place; this one is about a frame that *was* legitimately recorded,
//! then outlived the stack it was recorded on.
//!
//! [`Self::reset_stack_tracking`] closes this the same way it closes
//! the stale-poison half: it clears the shadow call stack entirely
//! whenever the task is known to have switched to a new stack, since no
//! frame recorded against an abandoned stack can ever be validly
//! returned to, and keeping it around risks exactly this collision for
//! no benefit.
//!
//! Recursion means the stack can grow without bound, and a host process
//! can't; [`MAX_CALL_STACK_DEPTH`] caps how many frames are retained,
//! discarding the oldest (outermost) frame once the cap is hit rather
//! than refusing the new one (the innermost, most-recently-made call is
//! the one most likely to be relevant to whatever the guest is doing
//! right now). Frames dropped this way are counted (see [`ShadowMap::
//! dropped_call_frames`]) rather than silently vanishing, so a report
//! can at least say "N frames were never checked" instead of implying a
//! false all-clear for arbitrarily deep recursion.
//!
//! # Turning `report_uninit` on for real (issue #68)
//!
//! [`ShadowMap::report_uninit`] and both codepaths that ever produce
//! [`ShadowState::Uninit`] (heap allocation, `execmem.rs`, and the
//! stack-growth path above) shipped in increment 2, but nothing ever set
//! the flag -- issue #65 scoped turning it on as a later increment,
//! since uninitialized-read detection is only as good as *every*
//! allocator/heap codepath's own `Uninit`-marking discipline, which
//! hadn't been audited yet. Issue #68 did that audit, the hard way: with
//! `report_uninit` flipped on behind a temporary env var, real pLhA
//! listing a 102-file archive produced 109,204 raw violation reports,
//! PhxAss 3,389, and even `fixtures/hello` -- a program that does
//! nothing but one `PutStr` -- produced 1. Two bugs in *this* module
//! accounted for nearly all of it, both latent in the code before this
//! flag ever ran for real and both invisible with the flag off, which is
//! exactly why nothing had caught them yet:
//!
//! - [`Self::check_write_byte`]'s below-SP grace-band arm (see
//!   [`Self::below_sp_violation_is_within_grace_band`]) forgave the
//!   violation but left the byte poisoned, so the value a `JSR`/push had
//!   just legitimately written read back as `Uninit` forever after. Now
//!   fixed to heal the byte to [`ShadowState::Valid`], the same
//!   promotion the ordinary (non-grace-band) `Uninit` write arm right
//!   below it already performs -- see that method's own doc for the
//!   detail.
//! - [`Self::update_stack_pointer`]'s growth path blanket-marked the
//!   whole newly-exposed delta `Uninit`, clobbering the `Valid` state
//!   the very push instruction that moved SP had just set (m68k writes
//!   as it decrements) -- see this module's "stack-pointer tracking" doc
//!   above for the full explanation and [`Self::
//!   promote_unaddressable_to_uninit`] for the fix.
//!
//! After both fixes, pLhA's count went to **0**, `fixtures/hello`'s to
//! **0**, and PhxAss's to 574 -- but those 574 come from only about six
//! distinct instructions, 568 of them a single one walking a table at a
//! fixed stride: 568 *different addresses*, which the `(pc, addr, kind)`
//! dedup key can't collapse since the address is part of the key. Two
//! more pieces of machinery turn that residual wall of near-identical
//! lines into something a developer can actually read and act on:
//!
//! - [`Self::report`] now rolls violations up **by PC** rather than
//!   printing one line per deduplicated entry -- see its own doc. This
//!   also fixes a robustness problem visible in the pre-fix pLhA
//!   numbers: 108,204 of those 109,204 reports were merely *counted* as
//!   suppressed once the flat log hit [`MAX_VIOLATIONS`], which made the
//!   report simultaneously enormous and silent about almost everything
//!   it found. Per-PC rollup makes the cap far harder to reach in
//!   practice, since a whole table-walk now costs one log entry instead
//!   of one per address touched.
//! - [`Self::ignore_pc`] lets a site a developer has already triaged be
//!   silenced without editing/rerunning with any file format. A
//!   valgrind-style suppression *file* was considered and deliberately
//!   deferred (see issue #68's own discussion): the measured need is one
//!   site, in application code volamos itself can just fix once verdict
//!   is reached, not (yet) noise from a shared, unpatchable, statically-
//!   linked runtime the way glibc is for valgrind -- the situation that
//!   would actually justify a shareable suppression file.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The maximum number of distinct violations [`ShadowMap`] will retain.
/// Once the log reaches this size, further distinct violations are
/// merely counted (see [`ShadowMap::suppressed_count`]) rather than
/// stored, so a guest bug that trips a fresh, never-before-seen
/// violation on every iteration of a tight loop can't exhaust host
/// memory building an unbounded log.
pub const MAX_VIOLATIONS: usize = 1000;

/// The state of one guest byte in a [`ShadowMap`].
///
/// Explicit `u8` reprs so the shadow map's backing storage is a plain,
/// cheap `Vec<u8>` (one byte of overhead per guest byte) rather than a
/// larger enum representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ShadowState {
    /// Addressable and holds a meaningful value -- either explicitly
    /// marked so, or (the default for the whole map -- see this
    /// module's doc) never touched by allocation tracking at all.
    Valid = 0,
    /// Addressable (part of a live allocation) but never written since
    /// it became addressable -- reading it is suspect (see
    /// [`ViolationKind::UninitRead`]), writing it is fine and makes it
    /// [`Valid`](Self::Valid).
    Uninit = 1,
    /// Not currently addressable: a heap redzone, a freed block, or
    /// below the guest stack pointer. Any access is a violation; see
    /// [`PoisonReason`] for which of those it was.
    Unaddressable = 2,
}

/// Why a range of bytes was marked [`ShadowState::Unaddressable`],
/// carried purely for diagnostics -- [`ShadowMap`]'s own logic never
/// branches on this, it's just reported in [`Violation`]/[`ShadowMap::
/// report`] so a developer can tell a redzone overrun apart from a
/// use-after-free at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoisonReason {
    /// Guard bytes placed around a live heap allocation, to catch a
    /// buffer overrun/underrun.
    Redzone,
    /// A block that was allocated and has since been freed (a
    /// use-after-free access lands here).
    Freed,
    /// Padding inserted purely for alignment, never meant to be
    /// accessed by guest code.
    AlignmentSlack,
    /// Guest-stack-relative space below the current stack pointer --
    /// AmigaOS convention (like most stack-based ABIs) is that this
    /// region is unreserved and any access to it is a bug (a "stack
    /// underflow"/reading below A7).
    BelowStackPointer,
}

impl fmt::Display for PoisonReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PoisonReason::Redzone => "heap redzone",
            PoisonReason::Freed => "freed block",
            PoisonReason::AlignmentSlack => "alignment slack",
            PoisonReason::BelowStackPointer => "below stack pointer",
        })
    }
}

impl PoisonReason {
    /// The reason's name as a machine-readable report spells it (`Display`
    /// is the phrase a person reads).
    pub fn name(self) -> &'static str {
        match self {
            PoisonReason::Redzone => "redzone",
            PoisonReason::Freed => "freed",
            PoisonReason::AlignmentSlack => "alignment_slack",
            PoisonReason::BelowStackPointer => "below_stack_pointer",
        }
    }

    /// All four variants -- used only by this module's own tests, to
    /// exercise the [`Self::ordinal`]/[`Self::from_ordinal`] round trip
    /// for every reason without hand-listing them a second time.
    #[cfg(test)]
    const ALL: [PoisonReason; 4] = [
        PoisonReason::Redzone,
        PoisonReason::Freed,
        PoisonReason::AlignmentSlack,
        PoisonReason::BelowStackPointer,
    ];

    /// This variant's ordinal, `0..4` -- the low bits of an
    /// [`ShadowState::Unaddressable`] shadow byte (see the module-level
    /// "shadow byte encoding" doc above [`ShadowMap`]).
    const fn ordinal(self) -> u8 {
        match self {
            PoisonReason::Redzone => 0,
            PoisonReason::Freed => 1,
            PoisonReason::AlignmentSlack => 2,
            PoisonReason::BelowStackPointer => 3,
        }
    }

    /// The variant for a given ordinal, or `None` if it's out of range.
    /// Only ordinals `0..4` are ever produced by [`Self::ordinal`], but a
    /// stray/corrupted shadow byte should decode to *something* sane
    /// rather than panic -- see [`ShadowMap::decode_byte`].
    const fn from_ordinal(ordinal: u8) -> Option<PoisonReason> {
        match ordinal {
            0 => Some(PoisonReason::Redzone),
            1 => Some(PoisonReason::Freed),
            2 => Some(PoisonReason::AlignmentSlack),
            3 => Some(PoisonReason::BelowStackPointer),
            _ => None,
        }
    }
}

/// Where a guest data access that was never backed by tracked memory
/// landed (issues #71/#72), carried purely for diagnostics, like
/// [`PoisonReason`]: it is what tells "you dereferenced NULL" apart from
/// "you walked off the end of RAM" apart from "you poked a hardware
/// register that this runtime doesn't have".
///
/// Unlike a [`PoisonReason`], none of these is ever stored in a shadow
/// byte -- the accesses they describe are not against poisoned memory,
/// they are against addresses with no memory (or, for the low-memory
/// ones, memory that is the runtime's own). They are worked out from the
/// address alone by [`ShadowMap::check_guest_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessSite {
    /// The first page of the address space (`0..0x100`): the usual
    /// signature of a NULL pointer, or a small offset from one (a field
    /// of a struct that was never allocated).
    NullPointer,
    /// The rest of the guarded low memory (`0x100..`[`LOW_MEMORY_GUARD_END`]),
    /// the 68000 exception vector table. On a real Amiga the CPU owns
    /// this; user code has no business reading or writing it. (The one exception, the `AbsExecBase`
    /// longword at address 4, is allowed.)
    VectorTable,
    /// A custom-chip, CIA, RTC or Gayle register window
    /// (`$BF0000-$BFFFFF`, `$DC0000-$DFFFFF`). volamos models none of
    /// those chips, so the access reads 0 / is dropped; a program
    /// touching them is doing something this runtime cannot honour.
    HardwareRegisters,
    /// The Kickstart ROM or its extension window
    /// (`$E00000-$E7FFFF`, `$F80000-$FFFFFF`): there is no ROM image.
    KickstartRom,
    /// The Zorro II AutoConfig window (`$E80000-$EFFFFF`).
    ZorroAutoconfig,
    /// Within 64 KiB after the end of a RAM region: the signature of an
    /// off-by-one or a loop that ran on past a buffer at the top of
    /// memory, rather than a garbage pointer.
    PastEndOfRam,
    /// Nowhere near any memory (a garbage pointer like `$AAAA4444`).
    Unmapped,
}

impl AccessSite {
    /// How far past the end of a RAM region an address still counts as
    /// [`Self::PastEndOfRam`].
    const PAST_END_SLACK: u64 = 0x1_0000;

    /// The site's name as a machine-readable report spells it (`Display`
    /// is the sentence a person reads).
    pub fn name(self) -> &'static str {
        match self {
            AccessSite::NullPointer => "null_pointer",
            AccessSite::VectorTable => "vector_table",
            AccessSite::HardwareRegisters => "hardware_registers",
            AccessSite::KickstartRom => "kickstart_rom",
            AccessSite::ZorroAutoconfig => "zorro_autoconfig",
            AccessSite::PastEndOfRam => "past_end_of_ram",
            AccessSite::Unmapped => "unmapped",
        }
    }
}

impl fmt::Display for AccessSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AccessSite::NullPointer => "NULL pointer or small offset from one",
            AccessSite::VectorTable => "exception vector table",
            AccessSite::HardwareRegisters => "hardware register window; no custom chips here",
            AccessSite::KickstartRom => "Kickstart ROM window; no ROM image here",
            AccessSite::ZorroAutoconfig => "Zorro AutoConfig window; no expansion boards here",
            AccessSite::PastEndOfRam => "just past the end of RAM",
            AccessSite::Unmapped => "not backed by any memory",
        })
    }
}

/// End (exclusive) of the low memory guest data accesses are not allowed
/// into: `0x000..0x400`, the whole classic 68000 exception vector table,
/// which is where the runtime's own structures begin
/// ([`crate::backend::TRAP_TABLE_BASE`]).
///
/// It used to stop at `0x200`, because the runtime kept things a guest
/// legitimately reads in the table's upper half: `version.library`'s node
/// (`C:Version` reads its `lib_Version`/`lib_IdString` -- this is how the
/// first version of this check, which guarded all of `0..0x400`, turned
/// out to report real Workbench software) and `dos.library`'s jump table.
/// Those moved above the table (issue #414), so now the guard matches the
/// table exactly and a stray access anywhere in it is reported.
///
/// That covers what the check is for: a NULL pointer plus any struct
/// offset under 1 KiB, and LawBreaker's `$0000`/`$0101`/`$0102` writes.
/// The allowed accesses are listed on [`ShadowMap::check_guest_access`].
pub const LOW_MEMORY_GUARD_END: u32 = 0x400;

const _: () = assert!(
    LOW_MEMORY_GUARD_END <= crate::backend::TRAP_TABLE_BASE,
    "the low-memory guard must stay below the runtime's own structures"
);

/// Addresses below this are classed as [`AccessSite::NullPointer`]
/// rather than [`AccessSite::VectorTable`].
const NULL_PAGE_END: u32 = 0x100;

/// What kind of bad access a [`Violation`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViolationKind {
    /// A read touched at least one [`ShadowState::Unaddressable`] byte.
    InvalidRead,
    /// A write touched at least one [`ShadowState::Unaddressable`] byte.
    /// The write still happens (see this module's "why violations, not
    /// panics" doc) -- this is a detector, not an enforcer.
    InvalidWrite,
    /// A read touched at least one [`ShadowState::Uninit`] byte, and
    /// [`ShadowMap::report_uninit`] is enabled. Off by default -- issue
    /// #65 scopes uninitialized-read detection as an optional later
    /// increment, since it needs every allocator/heap codepath to
    /// reliably mark freshly-allocated memory `Uninit` first, which
    /// this change doesn't attempt to audit for.
    UninitRead,
    /// [`ShadowMap::check_return`] found a stack slot it had previously
    /// recorded (via [`ShadowMap::record_call`]) a return address in,
    /// but the value now stored there doesn't match -- something wrote
    /// over the return address between the call and the return. See
    /// this module's "shadow call stack" doc for the reconciliation
    /// rule that keeps this from firing on legitimate non-`RTS`
    /// unwinding.
    ReturnAddressCorrupted,
}

/// One distinct kind of bad access, deduplicated by `(pc, addr, kind)`
/// -- see [`ShadowMap::record`]. `hits` counts how many times this
/// exact combination was seen, so a violation inside a tight guest loop
/// is reported once with an honest count instead of flooding the log
/// with copies of the same finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Violation {
    /// The guest program counter of the instruction (or, for a
    /// host-side library handler's access, the library call site) that
    /// caused this access -- see this module's "PC attribution" doc.
    pub pc: u32,
    /// The guest address of the first byte of the access that
    /// triggered this violation.
    pub addr: u32,
    /// The size in bytes of that access (1, 2, or 4).
    pub size: u8,
    /// What kind of bad access this was.
    pub kind: ViolationKind,
    /// Why the byte was poisoned, if this was an
    /// [`ViolationKind::InvalidRead`]/[`ViolationKind::InvalidWrite`]
    /// against an [`ShadowState::Unaddressable`] byte. `None` for
    /// [`ViolationKind::UninitRead`] (there's no "poison reason" for
    /// merely-uninitialized memory).
    pub reason: Option<PoisonReason>,
    /// Where the access landed, for the accesses that were never
    /// against shadowed memory at all: NULL/low-memory and wild-pointer
    /// reports (issues #71/#72), which are [`ViolationKind::InvalidRead`]/
    /// [`ViolationKind::InvalidWrite`] with this set and `reason` `None`.
    /// `None` for every other violation.
    pub site: Option<AccessSite>,
    /// For [`ViolationKind::ReturnAddressCorrupted`] only: the return
    /// address that [`ShadowMap::record_call`] recorded for this slot.
    /// `None` for every other kind.
    pub expected_return_addr: Option<u32>,
    /// For [`ViolationKind::ReturnAddressCorrupted`] only: the value
    /// [`ShadowMap::check_return`] actually found in that slot. `None`
    /// for every other kind.
    pub actual_return_addr: Option<u32>,
    /// How many times this exact `(pc, addr, kind)` combination has
    /// been recorded.
    pub hits: u64,
}

/// Which detector a [`Violation`] came from, for a count per detector
/// (`--report-json`, issue #458). `--sanitize-lowmem` and
/// `--sanitize-wild` are separate flags (#71/#72), so a harness that
/// turned one on wants its findings apart from the heap bugs `--sanitize`
/// reports on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViolationClass {
    /// A read or write of a redzone, freed or otherwise poisoned heap or
    /// stack byte.
    Heap,
    /// A read of memory never written ([`ViolationKind::UninitRead`]).
    Uninit,
    /// A corrupted return address ([`ViolationKind::ReturnAddressCorrupted`]).
    ReturnAddress,
    /// An access to the NULL page or the exception vector table
    /// (`--sanitize-lowmem`): [`AccessSite::NullPointer`] and
    /// [`AccessSite::VectorTable`].
    LowMemory,
    /// An access where no RAM is mapped (`--sanitize-wild`): every other
    /// [`AccessSite`].
    Wild,
}

impl ViolationClass {
    /// Every class, in the order a report lists them.
    pub const ALL: [ViolationClass; 5] = [
        ViolationClass::Heap,
        ViolationClass::Uninit,
        ViolationClass::ReturnAddress,
        ViolationClass::LowMemory,
        ViolationClass::Wild,
    ];

    /// The class's name as a machine-readable report spells it.
    pub fn name(self) -> &'static str {
        match self {
            ViolationClass::Heap => "heap",
            ViolationClass::Uninit => "uninit",
            ViolationClass::ReturnAddress => "return_address",
            ViolationClass::LowMemory => "low_memory",
            ViolationClass::Wild => "wild",
        }
    }
}

impl Violation {
    /// The detector this violation came from.
    pub fn class(&self) -> ViolationClass {
        match (self.kind, self.site) {
            (ViolationKind::UninitRead, _) => ViolationClass::Uninit,
            (ViolationKind::ReturnAddressCorrupted, _) => ViolationClass::ReturnAddress,
            (_, Some(AccessSite::NullPointer | AccessSite::VectorTable)) => {
                ViolationClass::LowMemory
            }
            (_, Some(_)) => ViolationClass::Wild,
            (_, None) => ViolationClass::Heap,
        }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.kind == ViolationKind::ReturnAddressCorrupted {
            // Deliberately not folded into the generic "N-byte
            // read/write at ADDR" phrasing below: this isn't an access
            // against a poisoned byte, it's a value mismatch, and the
            // two addresses being compared are the single most useful
            // thing such a report can print (see this module's "shadow
            // call stack" doc).
            write!(
                f,
                "return address corrupted at stack slot {addr:#010x}: expected {expected:#010x}, found {actual:#010x}",
                addr = self.addr,
                expected = self.expected_return_addr.unwrap_or(0),
                actual = self.actual_return_addr.unwrap_or(0),
            )?;
        } else {
            let access = match self.kind {
                ViolationKind::InvalidRead => "invalid",
                ViolationKind::InvalidWrite => "invalid",
                ViolationKind::UninitRead => "uninitialized",
                ViolationKind::ReturnAddressCorrupted => unreachable!(),
            };
            let verb = match self.kind {
                ViolationKind::InvalidRead | ViolationKind::UninitRead => "read",
                ViolationKind::InvalidWrite => "write",
                ViolationKind::ReturnAddressCorrupted => unreachable!(),
            };
            write!(
                f,
                "{access} {size}-byte {verb} at {addr:#010x}",
                size = self.size,
                addr = self.addr,
            )?;
            if let Some(reason) = self.reason {
                write!(f, " ({reason})")?;
            }
            if let Some(site) = self.site {
                write!(f, " ({site})")?;
            }
        }
        write!(f, " from PC {pc:#010x}", pc = self.pc)?;
        if self.hits > 1 {
            write!(f, " ({} hits)", self.hits)?;
        }
        Ok(())
    }
}

/// Key used to deduplicate violations -- see [`ShadowMap::record`].
type ViolationKey = (u32, u32, ViolationKind);

/// Shadow-byte encoding used by [`ShadowMap::bytes`].
///
/// This module originally stored `states: Vec<ShadowState>` alongside a
/// `reasons: HashMap<u32, PoisonReason>` recording *why* each
/// currently-`Unaddressable` byte was poisoned. That was fine for the
/// 32-byte heap redzones this detector shipped with -- a handful of
/// hash-map entries per allocation is noise -- but it doesn't scale to
/// the feature this module was always heading towards: poisoning the
/// entire below-stack-pointer region of guest memory (see
/// [`PoisonReason::BelowStackPointer`]) as
/// [`ShadowMap::mark_unaddressable`] is called over larger and larger
/// ranges. A `HashMap<u32, PoisonReason>` entry costs on the order of
/// 48 bytes of host memory (the u32 key, the enum value, and the open-
/// addressing/bucket overhead) *per poisoned guest byte* -- for a
/// 16 MiB guest with even a modest stack-guard region, that's millions
/// of entries and tens of megabytes of host RAM to store two bits of
/// real information, plus a hash of the address on every poison call
/// *and* every violation lookup on the hot access path.
///
/// So the reason is folded directly into the same `Vec<u8>` that already
/// stores one entry per guest byte (`states`, now `bytes`), at zero
/// extra memory cost and with plain array indexing instead of a hash
/// lookup:
///
/// - `0` ([`VALID_BYTE`]) -- [`ShadowState::Valid`].
/// - `1` ([`UNINIT_BYTE`]) -- [`ShadowState::Uninit`].
/// - `0x80 | ordinal` ([`UNADDRESSABLE_TAG`] bit set) --
///   [`ShadowState::Unaddressable`], with the low bits holding the
///   poisoned [`PoisonReason`]'s ordinal (see
///   [`PoisonReason::ordinal`]/[`PoisonReason::from_ordinal`]). The high
///   bit is what [`ShadowMap::decode_byte`] tests first; there are only
///   four reasons today, so the low bits never come close to colliding
///   with it, but tagging in the high bit rather than just using values
///   `2..6` makes that invariant self-evident at every call site instead
///   of relying on `PoisonReason` never growing past four variants.
///
/// [`ShadowMap::encode_unaddressable`]/[`ShadowMap::decode_byte`] are the
/// only places that know this layout; everything else in this module
/// (and all of its public API) talks in [`ShadowState`]/[`PoisonReason`]
/// as before.
const VALID_BYTE: u8 = 0;
const UNINIT_BYTE: u8 = 1;
const UNADDRESSABLE_TAG: u8 = 0x80;

/// The tracked guest stack region and the last SP [`ShadowMap::
/// update_stack_pointer`] observed inside it -- see this module's
/// "stack-pointer tracking" doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StackRegion {
    /// Lowest tracked address -- the far end of the stack, reached only
    /// by a runaway overflow.
    base: u32,
    /// Highest tracked address (inclusive) -- where the stack started
    /// out empty, e.g. a task's `tc_SPUpper`.
    top: u32,
    /// The last SP seen while it was inside `[base, top]`, or `None` if
    /// the most recently observed SP was outside that range (tracking
    /// is suspended -- see [`ShadowMap::update_stack_pointer`]).
    sp: Option<u32>,
}

/// The maximum number of outstanding call frames [`ShadowMap`]'s shadow
/// call stack retains -- see this module's "shadow call stack" doc for
/// why the *oldest* frame is dropped once this is exceeded, and
/// [`ShadowMap::dropped_call_frames`] for how the drop is surfaced
/// rather than silently forgotten. Comfortably deeper than any
/// realistic non-pathological guest call depth, while still bounding
/// host memory against runaway/infinite guest recursion.
pub const MAX_CALL_STACK_DEPTH: usize = 4096;

/// How far below the tracked stack pointer an access is still forgiven,
/// in bytes -- see
/// [`ShadowMap::below_sp_violation_is_within_grace_band`] for the full
/// reasoning. Sized to cover the largest single-instruction stack push
/// on this CPU family: not `movem.l` with all sixteen registers (64
/// bytes), but `fmovem.x` with all eight FPU registers, each 96-bit
/// extended precision (12 bytes), for 96 bytes; anything deeper than one
/// instruction's worth of push is a genuine use of released or
/// never-reserved stack.
pub const BELOW_SP_GRACE_BYTES: u32 = 96;

/// One outstanding call recorded by [`ShadowMap::record_call`] -- the
/// stack slot a return address was pushed to, and the value that was
/// pushed there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CallFrame {
    /// The guest address of the stack slot holding the return address
    /// (i.e. the SP immediately after the call's `JSR` pushed it).
    slot_sp: u32,
    /// The return address that was pushed there.
    return_addr: u32,
}

/// A per-guest-byte shadow memory used to detect invalid/uninitialized
/// accesses. See this module's doc for the full design rationale.
///
/// # Interior mutability of the violation log
///
/// [`crate::memory::AddressSpace::read_u8`] (and this crate's
/// [`crate::memory::FlatMemory`] read fast paths) take `&self`, not
/// `&mut self` -- reading guest memory has never needed mutable access,
/// and changing that trait would ripple `&mut` requirements out into
/// every one of this crate's many call sites that currently only
/// borrow memory immutably to read it. So the violation log
/// (`violations`/`index`/`suppressed`) uses [`RefCell`]/[`Cell`] to let
/// [`Self::check_read`] record a violation through a shared reference;
/// `bytes` (the actual poison bookkeeping -- see the "shadow byte
/// encoding" doc above) doesn't need this, since every method that
/// mutates it ([`Self::mark_valid`] and friends, and the write path's
/// `Uninit` -> `Valid` promotion) already has `&mut self` (guest writes
/// go through `FlatMemory::write_u8`, which does take `&mut self`).
#[derive(Debug, Clone)]
pub struct ShadowMap {
    /// One encoded byte per guest byte, in address-ordered, non-
    /// overlapping segments -- one per run of guest RAM (issue #332: a
    /// memory map has chip, slow, Zorro and CPU-board RAM at separate
    /// addresses, not one block from 0). An address outside every
    /// segment is unshadowed and reads as [`ShadowState::Valid`]. See
    /// the "shadow byte encoding" doc above. Replaces the old
    /// `states: Vec<ShadowState>` + `reasons: HashMap<u32, PoisonReason>`
    /// pair; decode with [`Self::decode_byte`], encode with
    /// [`Self::encode_unaddressable`]/[`VALID_BYTE`]/[`UNINIT_BYTE`].
    /// Every access by address goes through [`Self::slot`],
    /// [`Self::slot_mut`] or [`Self::fill_with`], never indexing a
    /// segment directly.
    segments: Vec<ShadowSegment>,
    /// Deduplicated violations seen so far, in first-seen order. Capped
    /// at [`MAX_VIOLATIONS`] distinct entries. `RefCell`-wrapped -- see
    /// this struct's doc.
    violations: RefCell<Vec<Violation>>,
    /// Maps `(pc, addr, kind)` to that violation's index in
    /// `violations`, so a repeat access bumps the existing entry's
    /// `hits` instead of appending a duplicate.
    index: RefCell<HashMap<ViolationKey, usize>>,
    /// How many violations were seen but not recorded because the log
    /// was already full (see [`Self::suppressed_count`]).
    suppressed: Cell<u64>,
    /// The most recent guest PC published via [`Self::set_current_pc`].
    /// Starts at `0` (a plausible-looking but essentially meaningless
    /// value) until the run loop publishes a real one -- see this
    /// module's "PC attribution" doc.
    current_pc: u32,
    /// Whether [`ViolationKind::UninitRead`] is reported at all. Off by
    /// default -- see [`ViolationKind::UninitRead`]'s doc.
    pub report_uninit: bool,
    /// Whether a guest data access into the exception vector table
    /// (`0..`[`LOW_MEMORY_GUARD_END`]) is reported -- the NULL-pointer
    /// half of Enforcer's bug class (issue #71). Off by default; see
    /// [`Self::check_guest_access`].
    pub report_low_memory: bool,
    /// Whether a guest data access to an address with no memory behind
    /// it is reported -- the wild-pointer half (issue #72). Off by
    /// default; see [`Self::check_guest_access`].
    pub report_wild: bool,
    /// One entry per `Supervisor()` routine currently running: the stack
    /// pointer its `RTE` pops back to (see [`Self::begin_supervisor`]).
    /// Empty outside one. The supervisor bit itself can't answer this:
    /// volamos runs every guest in supervisor mode from reset (nothing
    /// drops it to user mode), so SR says nothing about whether the
    /// program asked for it.
    supervisor_limits: Vec<u32>,
    /// Set for exactly the one bus read that fetches an exception
    /// vector (see [`Self::note_vector_fetch`]); that read is the CPU's,
    /// not a data access of the guest's.
    vector_fetch_pending: Cell<bool>,
    /// The tracked stack region and last-seen SP, or `None` until
    /// [`Self::begin_stack_tracking`] is called -- see this module's
    /// "stack-pointer tracking" doc.
    stack: Option<StackRegion>,
    /// Outstanding call frames recorded by [`Self::record_call`],
    /// oldest first -- see this module's "shadow call stack" doc.
    /// Bounded at [`MAX_CALL_STACK_DEPTH`].
    call_stack: VecDeque<CallFrame>,
    /// How many call frames were discarded because [`Self::record_call`]
    /// was invoked while the stack was already at
    /// [`MAX_CALL_STACK_DEPTH`] -- see [`Self::dropped_call_frames`].
    dropped_call_frames: u64,
    /// PCs a caller has silenced via [`Self::ignore_pc`] -- checked by
    /// [`Self::record`]/[`Self::record_return_corruption`] before either
    /// does any dedup/log bookkeeping, so an ignored site's violations
    /// cost only the hash-set lookup, not a wasted log entry. See
    /// [`Self::ignore_pc`]'s own doc for why this is a per-invocation
    /// flag rather than a suppression file.
    ignored_pcs: HashSet<u32>,
    /// Set by the run loop for exactly the duration of one instruction's
    /// execution when that instruction is a real 68000's `CLR <ea>` with
    /// a memory destination (see [`Self::set_clr_dummy_read_pending`]).
    /// On that one CPU, `CLR` genuinely reads its destination before
    /// writing zero -- a documented hardware quirk the 68010+ removed --
    /// but the value is discarded and the byte is about to become
    /// [`ShadowState::Valid`] regardless, so it is not the kind of
    /// uninitialized read `--sanitize-uninit` exists to catch (issue
    /// #222). Only suppresses [`ViolationKind::UninitRead`]; an
    /// [`ShadowState::Unaddressable`] destination still reports --
    /// `CLR` through a bad pointer is a real bug the quirk doesn't
    /// excuse. `Cell`-wrapped for the same reason as `suppressed`: the
    /// run loop sets/clears it from [`Self::set_clr_dummy_read_pending`]
    /// (`&self`), matching [`Self::check_read`]'s own signature.
    clr_dummy_read_pending: Cell<bool>,
    /// The address of the word a 68000/68010 `MOVEM <ea>,<list>` reads
    /// and discards after its last register, set by the run loop for the
    /// duration of that one instruction (see
    /// [`Self::set_movem_dummy_read`]). In a register restore that word
    /// is usually the first local of the function's frame, often never
    /// written, so without this every such epilogue reports. Unlike
    /// [`Self::clr_dummy_read_pending`], it excuses only those two bytes:
    /// the registers' own loads from `Uninit` memory still report, as
    /// does an `Unaddressable` dummy word.
    movem_dummy_read: Cell<Option<u32>>,
    /// Whether [`Self::sites`] is kept: set for a run a debugger can attach
    /// to (`--gdbserver`) from its start, so that a site hit before one
    /// attached is not new to it.
    pub track_sites: bool,
    /// Whether a debugger stops the program at a violation: set by the
    /// runtime while one is attached (see [`Self::set_stop_on_new_site`]).
    stop_on_new_site: bool,
    /// Every PC a violation was recorded at, the suppressed ones past
    /// [`MAX_VIOLATIONS`] included. Not capped, as there are no more of
    /// them than instructions in the program. `RefCell`-wrapped for the
    /// same reason as `violations`.
    sites: RefCell<HashSet<u32>>,
    /// The PC [`Self::sites`] was last given: a bad access repeated in a
    /// loop costs a comparison, not a hash insert.
    last_site: Cell<Option<u32>>,
    /// The first violation at each new PC while [`Self::stop_on_new_site`]
    /// is set, in order, until the debugger takes it
    /// ([`Self::take_new_site`]). `RefCell`-wrapped for the same reason as
    /// `violations`.
    new_sites: RefCell<VecDeque<Violation>>,
    /// Set while [`Self::new_sites`] is not empty; shared with the CPU,
    /// which cannot reach the shadow map between instructions
    /// ([`Self::new_site_flag`]).
    new_site_flag: Arc<AtomicBool>,
}

/// One run of shadowed guest memory: `bytes[i]` is the shadow of guest
/// address `base + i`.
#[derive(Debug, Clone)]
struct ShadowSegment {
    base: u32,
    bytes: Vec<u8>,
}

impl ShadowSegment {
    fn end(&self) -> u64 {
        u64::from(self.base) + self.bytes.len() as u64
    }
}

impl ShadowMap {
    /// Creates a new shadow map covering `len` guest bytes from address
    /// 0, all initially [`ShadowState::Valid`] (see this module's doc
    /// for why).
    pub fn new(len: usize) -> Self {
        Self::with_ranges(&[(0, len as u64)])
    }

    /// Creates a shadow map over each `[base, end)` range of guest RAM
    /// (address-ordered, non-overlapping; `end` is a `u64` so a range
    /// can end at the top of the 32-bit space), all initially
    /// [`ShadowState::Valid`]. [`VALID_BYTE`] is 0, so a large range is
    /// a lazily zeroed allocation: only the pages the guest's
    /// allocations and stack actually touch cost memory.
    pub fn with_ranges(ranges: &[(u32, u64)]) -> Self {
        debug_assert!(
            ranges.windows(2).all(|w| w[0].1 <= u64::from(w[1].0)),
            "shadow ranges must be address-ordered and non-overlapping: {ranges:?}"
        );
        Self {
            segments: ranges
                .iter()
                .filter(|&&(base, end)| end > u64::from(base))
                .map(|&(base, end)| ShadowSegment {
                    base,
                    bytes: vec![VALID_BYTE; (end - u64::from(base)) as usize],
                })
                .collect(),
            violations: RefCell::new(Vec::new()),
            index: RefCell::new(HashMap::new()),
            suppressed: Cell::new(0),
            current_pc: 0,
            report_uninit: false,
            report_low_memory: false,
            report_wild: false,
            supervisor_limits: Vec::new(),
            vector_fetch_pending: Cell::new(false),
            stack: None,
            call_stack: VecDeque::new(),
            dropped_call_frames: 0,
            ignored_pcs: HashSet::new(),
            clr_dummy_read_pending: Cell::new(false),
            movem_dummy_read: Cell::new(None),
            track_sites: false,
            stop_on_new_site: false,
            sites: RefCell::new(HashSet::new()),
            last_site: Cell::new(None),
            new_sites: RefCell::new(VecDeque::new()),
            new_site_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Marks (or clears) the real-68000 `CLR`-dummy-read exemption for
    /// the single instruction about to execute (or that just finished)
    /// -- see [`Self::clr_dummy_read_pending`]'s doc for what this
    /// excuses and why. The run loop is responsible for calling this
    /// with `true` immediately before such an instruction executes and
    /// `false` immediately after every instruction (whether or not it
    /// set `true`), so the exemption can never leak into the next one.
    pub(crate) fn set_clr_dummy_read_pending(&self, pending: bool) {
        self.clr_dummy_read_pending.set(pending);
    }

    /// Sets (or clears, with `None`) the address of the `MOVEM` dummy
    /// word for the single instruction about to execute -- see
    /// [`Self::movem_dummy_read`]'s doc. Same contract as
    /// [`Self::set_clr_dummy_read_pending`]: the run loop clears it after
    /// every instruction.
    pub(crate) fn set_movem_dummy_read(&self, addr: Option<u32>) {
        self.movem_dummy_read.set(addr);
    }

    /// Marks the start of a `Supervisor()` routine whose `RTE` will pop
    /// the stack back to `limit`: until the published stack pointer
    /// reaches it, the guest is doing what only supervisor code may
    /// legitimately do -- including owning the vector table, so
    /// [`Self::check_guest_access`]'s low-memory check stands down.
    /// Called by the `Supervisor` handler.
    ///
    /// Keyed on the stack pointer rather than the routine's return
    /// address because the `RTE` pops its frame wherever it lands: a
    /// routine may `RTE` somewhere else entirely (a `longjmp`-style
    /// unwind), which a return-address test would never see, leaving the
    /// check off for the rest of the run. Nested calls stack up.
    pub(crate) fn begin_supervisor(&mut self, limit: u32) {
        self.supervisor_limits.push(limit);
    }

    /// Marks the *next* bus read as the CPU fetching an exception
    /// vector rather than the guest reading memory. The `m68k` crate
    /// reads a vector with an ordinary `read_long` after setting the
    /// supervisor bit and pushing the frame, so neither the published
    /// supervisor state (which is that of the instruction that trapped)
    /// nor the address tells the two apart -- but it calls
    /// `AddressBus::ipl_release_sample` immediately before, and only
    /// there (m68k 0.17.0, `jump_vector`), which is how the bus impl
    /// knows. A guest-visible exception (an unimplemented FPU
    /// instruction, say) would otherwise report a low-memory read at its
    /// own vector.
    pub(crate) fn note_vector_fetch(&self) {
        self.vector_fetch_pending.set(true);
    }

    /// Whether every byte of `[addr, addr + size)` lies in a shadowed
    /// (i.e. RAM-backed) segment.
    fn is_mapped(&self, addr: u32, size: u8) -> bool {
        let first = u64::from(addr);
        let last = first + u64::from(size.max(1)) - 1;
        // Common case: one segment holds the whole access.
        if self
            .segments
            .iter()
            .any(|seg| first >= u64::from(seg.base) && last < seg.end())
        {
            return true;
        }
        // Otherwise it can still straddle two adjacent segments.
        (0..u64::from(size)).all(|i| {
            self.segments
                .iter()
                .any(|seg| first + i >= u64::from(seg.base) && first + i < seg.end())
        })
    }

    /// Classifies an address with no memory behind it.
    fn classify_unmapped(&self, addr: u32) -> AccessSite {
        match addr {
            0xBF_0000..=0xBF_FFFF | 0xDC_0000..=0xDF_FFFF => AccessSite::HardwareRegisters,
            0xE8_0000..=0xEF_FFFF => AccessSite::ZorroAutoconfig,
            0xE0_0000..=0xE7_FFFF | 0xF8_0000..=0xFF_FFFF => AccessSite::KickstartRom,
            _ if self.segments.iter().any(|seg| {
                u64::from(addr) >= seg.end()
                    && u64::from(addr) < seg.end() + AccessSite::PAST_END_SLACK
            }) =>
            {
                AccessSite::PastEndOfRam
            }
            _ => AccessSite::Unmapped,
        }
    }

    /// Checks one *guest* data access -- one the emulated CPU itself put
    /// on the bus, not an instruction fetch and not a native library
    /// handler's (those reach memory through [`crate::memory::
    /// AddressSpace`], which never calls this) -- for the two bug classes
    /// Enforcer exists to catch (issues #71 and #72):
    ///
    /// - **Low memory** (when [`Self::report_low_memory`] is on): any
    ///   access overlapping `0..`[`LOW_MEMORY_GUARD_END`], the exception
    ///   vector table, a NULL pointer's usual destination. Allowed: the
    ///   `AbsExecBase` longword read at address 4 that every program
    ///   starts with; anything in supervisor mode (which owns the
    ///   table: inside a `Supervisor()` routine); and the CPU's own vector
    ///   fetches.
    /// - **Wild pointers** (when [`Self::report_wild`] is on): any access
    ///   touching an address no RAM backs. The access itself stays total,
    ///   as [`crate::memory::AddressSpace`] promises -- reads give 0,
    ///   writes vanish -- this only reports it. Applies in supervisor
    ///   mode too.
    ///
    /// Why this is not "poison the reserved region in the shadow map",
    /// which is how the issues first framed it: the region is the
    /// runtime's own, written constantly by handlers, and a shadow poison
    /// would have to be lifted around every one. Keying on the access
    /// *path* is exact instead -- only the guest CPU goes through the bus
    /// impl -- and needs no per-byte state at all. Library bases and
    /// `ExecBase` sit above the guarded range, so the fields a guest
    /// legitimately reads there are never affected.
    ///
    /// A multi-byte access reports once, at its first offending byte,
    /// like [`Self::check_read`].
    pub(crate) fn check_guest_access(&self, addr: u32, size: u8, write: bool) {
        // Consumed unconditionally, so a marker can never outlive the
        // vector read it was set for.
        if self.vector_fetch_pending.replace(false) {
            return;
        }
        if !self.report_low_memory && !self.report_wild {
            return;
        }
        // The dummy reads a real 68000 makes (a MOVEM's word past its last
        // register, a CLR's look at its destination) are the CPU's, not the
        // program's: `check_read` excuses them, and so does this.
        if !write && (self.clr_dummy_read_pending.get() || self.is_movem_dummy_read(addr)) {
            return;
        }
        let kind = if write {
            ViolationKind::InvalidWrite
        } else {
            ViolationKind::InvalidRead
        };
        if self.report_wild && !self.is_mapped(addr, size) {
            // Report at the first byte that is not mapped, so a
            // straddling access names the address that actually failed.
            let bad = (0..u32::from(size))
                .map(|i| addr.wrapping_add(i))
                .find(|&a| !self.is_mapped(a, 1))
                .unwrap_or(addr);
            self.record_with(bad, size, kind, None, Some(self.classify_unmapped(bad)));
            return;
        }
        if self.report_low_memory
            && self.supervisor_limits.is_empty()
            && addr < LOW_MEMORY_GUARD_END
            && !(!write && addr == 4 && size == 4)
        {
            let site = if addr < NULL_PAGE_END {
                AccessSite::NullPointer
            } else {
                AccessSite::VectorTable
            };
            self.record_with(addr, size, kind, None, Some(site));
        }
    }

    /// Whether `addr` is a byte of the `MOVEM` dummy word.
    fn is_movem_dummy_read(&self, addr: u32) -> bool {
        self.movem_dummy_read
            .get()
            .is_some_and(|dummy| addr.wrapping_sub(dummy) < 2)
    }

    /// The number of guest bytes this map covers.
    pub fn len(&self) -> usize {
        self.segments.iter().map(|s| s.bytes.len()).sum()
    }

    /// Returns `true` if this map covers zero bytes.
    pub fn is_empty(&self) -> bool {
        self.segments.iter().all(|s| s.bytes.is_empty())
    }

    /// Every shadow byte, segment after segment, for tests that compare
    /// before/after states.
    #[cfg(test)]
    fn snapshot(&self) -> Vec<u8> {
        self.segments.iter().flat_map(|s| s.bytes.clone()).collect()
    }

    /// The shadow byte of `addr`, or `None` if it is outside every
    /// segment. The first segment (guest RAM from address 0) is tried
    /// first: it holds the stack and, usually, everything a hot access
    /// touches.
    #[inline]
    fn slot(&self, addr: u32) -> Option<&u8> {
        // One compare per segment: `addr - base` wraps for an address
        // below the segment, which is then far past its length.
        self.segments
            .iter()
            .find_map(|s| s.bytes.get(addr.wrapping_sub(s.base) as usize))
    }

    #[inline]
    fn slot_mut(&mut self, addr: u32) -> Option<&mut u8> {
        self.segments
            .iter_mut()
            .find_map(|s| s.bytes.get_mut(addr.wrapping_sub(s.base) as usize))
    }

    /// Calls `f` on the shadow bytes of `[addr, addr + len)`, one slice
    /// per segment the range overlaps (clamped to each segment's bounds,
    /// so a range running off the end of RAM, or across a gap, touches
    /// only shadowed bytes and can never panic). Shared by every
    /// range-wide mutation; see this crate's "out-of-range is total, not
    /// an error" convention ([`crate::memory::AddressSpace`]'s doc).
    fn fill_with(&mut self, addr: u32, len: u32, mut f: impl FnMut(&mut [u8])) {
        if len == 0 {
            return;
        }
        let start = u64::from(addr);
        let end = start + u64::from(len);
        for seg in &mut self.segments {
            let lo = start.max(u64::from(seg.base));
            let hi = end.min(seg.end());
            if hi > lo {
                let base = u64::from(seg.base);
                f(&mut seg.bytes[(lo - base) as usize..(hi - base) as usize]);
            }
        }
    }

    /// Encodes `reason` as an [`ShadowState::Unaddressable`] shadow byte
    /// -- see the "shadow byte encoding" doc above [`ShadowMap`].
    fn encode_unaddressable(reason: PoisonReason) -> u8 {
        UNADDRESSABLE_TAG | reason.ordinal()
    }

    /// Decodes one raw shadow byte into its [`ShadowState`] and (for
    /// [`ShadowState::Unaddressable`]) [`PoisonReason`] -- the inverse of
    /// [`VALID_BYTE`]/[`UNINIT_BYTE`]/[`Self::encode_unaddressable`].
    ///
    /// An [`UNADDRESSABLE_TAG`]-tagged byte whose low bits don't decode
    /// to a known [`PoisonReason`] can't actually occur (every write to
    /// `bytes` goes through [`Self::encode_unaddressable`] with a real
    /// `PoisonReason`), but falling back to `Redzone` rather than
    /// panicking or `unwrap`-ing keeps this decode total, matching this
    /// crate's general "out-of-range/unexpected is handled, not a panic"
    /// convention (see [`crate::memory::AddressSpace`]'s doc).
    fn decode_byte(byte: u8) -> (ShadowState, Option<PoisonReason>) {
        if byte & UNADDRESSABLE_TAG != 0 {
            let reason = PoisonReason::from_ordinal(byte & !UNADDRESSABLE_TAG)
                .unwrap_or(PoisonReason::Redzone);
            (ShadowState::Unaddressable, Some(reason))
        } else if byte == UNINIT_BYTE {
            (ShadowState::Uninit, None)
        } else {
            (ShadowState::Valid, None)
        }
    }

    /// Marks `[addr, addr + len)` [`ShadowState::Valid`] (addressable,
    /// initialized), clearing any [`PoisonReason`] over that range.
    /// Used both to bring a freshly-allocated block into service and
    /// (by the access path itself) to clear [`ShadowState::Uninit`] the
    /// moment guest or host code writes to it -- see
    /// [`crate::memory`]'s write path.
    pub fn mark_valid(&mut self, addr: u32, len: u32) {
        self.fill_with(addr, len, |bytes| bytes.fill(VALID_BYTE));
    }

    /// Marks `[addr, addr + len)` [`ShadowState::Uninit`] (addressable,
    /// but not yet written) -- typically called right after a heap
    /// allocator hands out a fresh block, before the guest has had a
    /// chance to initialize it.
    pub fn mark_uninit(&mut self, addr: u32, len: u32) {
        self.fill_with(addr, len, |bytes| bytes.fill(UNINIT_BYTE));
    }

    /// Marks `[addr, addr + len)` [`ShadowState::Unaddressable`] for
    /// `reason` -- a redzone, a freed block, alignment slack, or space
    /// below the stack pointer. Any subsequent access to these bytes
    /// (until the range is next `mark_valid`/`mark_uninit`'d) is a
    /// violation.
    pub fn mark_unaddressable(&mut self, addr: u32, len: u32, reason: PoisonReason) {
        let byte = Self::encode_unaddressable(reason);
        self.fill_with(addr, len, |bytes| bytes.fill(byte));
    }

    /// Promotes every byte in `[addr, addr + len)` that is currently
    /// [`ShadowState::Unaddressable`] to [`ShadowState::Uninit`],
    /// leaving any byte that is already [`ShadowState::Valid`] (or
    /// already [`ShadowState::Uninit`]) untouched. Used by
    /// [`Self::update_stack_pointer`]'s growth path instead of a
    /// blanket [`Self::mark_uninit`] over the same range -- see this
    /// module's "stack-pointer tracking" doc for why a blanket mark is
    /// wrong (it clobbers the `Valid` state the push instruction that
    /// moved SP just set) and [`Self::check_write_byte`]'s grace-band
    /// arm for the other half of the same story.
    ///
    /// Deliberately a direct loop over the raw `bytes` slice -- checking
    /// the tag bit ([`UNADDRESSABLE_TAG`]) rather than going through
    /// [`Self::state`]/[`Self::decode_byte`] -- rather than anything
    /// that scans more than `len` bytes: this is called from
    /// [`Self::update_stack_pointer`], which the run loop invokes once
    /// per instruction, and the delta here is typically tiny (2, 4, or
    /// up to [`BELOW_SP_GRACE_BYTES`] bytes for the widest single-
    /// instruction `MOVEM`), so a per-byte loop over just the delta
    /// costs nothing extra worth avoiding -- see [`Self::fill_with`]
    /// for why this can never touch more than `[addr, addr + len)`
    /// clamped to the map's own bounds.
    fn promote_unaddressable_to_uninit(&mut self, addr: u32, len: u32) {
        self.fill_with(addr, len, |bytes| {
            for byte in bytes {
                if *byte & UNADDRESSABLE_TAG != 0 {
                    *byte = UNINIT_BYTE;
                }
            }
        });
    }

    /// The current [`ShadowState`] of `addr`, or [`ShadowState::Valid`]
    /// if `addr` is out of range -- out-of-range guest addresses are
    /// already handled (as reading `0`/dropping the write) by
    /// [`crate::memory::AddressSpace`] itself, so the shadow map has
    /// nothing useful to add there.
    pub fn state(&self, addr: u32) -> ShadowState {
        self.slot(addr)
            .map_or(ShadowState::Valid, |&b| Self::decode_byte(b).0)
    }

    /// The [`PoisonReason`] `addr` was poisoned for, or `None` if `addr`
    /// is out of range or not currently [`ShadowState::Unaddressable`].
    /// Exposed publicly (not just used internally by
    /// [`Self::check_read_byte`]/[`Self::check_write_byte`]) since a
    /// caller writing its own diagnostics -- e.g. dumping shadow-map
    /// state around a crash -- wants the same "why is this poisoned"
    /// answer the violation log already reports.
    pub fn poison_reason(&self, addr: u32) -> Option<PoisonReason> {
        self.slot(addr).and_then(|&b| Self::decode_byte(b).1)
    }

    /// Publishes `pc` as the guest program counter responsible for
    /// accesses from now until the next call -- see this module's "PC
    /// attribution" doc. Called once per instruction/batch by the CPU
    /// run loop.
    pub fn set_current_pc(&mut self, pc: u32) {
        self.current_pc = pc;
        // A vector-fetch marker only ever covers the read inside the
        // instruction that set it; if that read never reached the bus (a
        // fault), it must not excuse a real access in the next one.
        self.vector_fetch_pending.set(false);
    }

    /// The most recently published PC -- see [`Self::set_current_pc`].
    pub fn current_pc(&self) -> u32 {
        self.current_pc
    }

    /// How many violations were seen after the log reached
    /// [`MAX_VIOLATIONS`] distinct entries, and so were counted but not
    /// stored.
    pub fn suppressed_count(&self) -> u64 {
        self.suppressed.get()
    }

    /// The distinct (deduplicated) violations recorded so far, in
    /// first-seen order. Returns a snapshot (`Vec` clone) rather than a
    /// borrowed slice since the log lives behind a [`RefCell`] (see this
    /// struct's doc) -- fine for a report printed once, after a run
    /// finishes, not a hot-path call.
    pub fn violations(&self) -> Vec<Violation> {
        self.violations.borrow().clone()
    }

    /// Drops every recorded violation whose PC is in one of `ranges`
    /// (`[start, end)` guest addresses) and returns how many events
    /// (counting repeats) went. For code that is not the guest's own: a
    /// real `68040.library`/`68060.library` under `--cpu-library` stands in
    /// for the CPU's microcode, and its FPSP handlers legitimately work in
    /// the stack below `SP` while they rearrange an exception frame, so what
    /// the sanitizer reports from there is not a bug in the program under
    /// test. Done once at the end of a run, after the ranges are known,
    /// rather than as a check on every access.
    pub fn forget_violations_in(&self, ranges: &[(u32, u32)]) -> u64 {
        let mut dropped = 0;
        let mut violations = self.violations.borrow_mut();
        violations.retain(|v| {
            let inside = ranges.iter().any(|&(s, e)| v.pc >= s && v.pc < e);
            if inside {
                dropped += v.hits;
            }
            !inside
        });
        // The index maps each key to its position in the log: positions
        // moved, so rebuild it from what is left (a dropped key is then
        // free to be recorded afresh).
        let mut index = self.index.borrow_mut();
        index.clear();
        for (i, v) in violations.iter().enumerate() {
            index.insert((v.pc, v.addr, v.kind), i);
        }
        dropped
    }

    /// Total number of violation events recorded, counting repeats
    /// (i.e. summing every [`Violation::hits`]) but not suppressed
    /// ones. `0` means a clean run.
    pub fn violation_count(&self) -> u64 {
        self.violations.borrow().iter().map(|v| v.hits).sum()
    }

    /// Records one bad access at `addr` of `size` bytes, kind `kind`,
    /// poisoned for `reason` (`None` for [`ViolationKind::UninitRead`]).
    /// Deduplicates by `(pc, addr, kind)` -- using [`Self::current_pc`]
    /// as the PC -- bumping [`Violation::hits`] on a repeat rather than
    /// appending a new entry, and does nothing once the log already
    /// holds [`MAX_VIOLATIONS`] distinct entries and this would be a
    /// brand new one (repeats of an already-logged violation still bump
    /// their existing `hits` even after the cap is hit, since that's
    /// O(1) and doesn't grow the log). Takes `&self` -- see this
    /// struct's "interior mutability" doc.
    fn record(
        &self,
        addr: u32,
        size: u8,
        kind: ViolationKind,
        reason: Option<PoisonReason>,
    ) -> bool {
        self.record_with(addr, size, kind, reason, None)
    }

    /// [`Self::record`], optionally carrying the [`AccessSite`] of an
    /// access that was never against shadowed memory (issues #71/#72).
    fn record_with(
        &self,
        addr: u32,
        size: u8,
        kind: ViolationKind,
        reason: Option<PoisonReason>,
        site: Option<AccessSite>,
    ) -> bool {
        let pc = self.current_pc;
        if self.ignored_pcs.contains(&pc) {
            return false;
        }
        let key: ViolationKey = (pc, addr, kind);
        self.push_violation(
            key,
            Violation {
                pc,
                addr,
                size,
                kind,
                reason,
                site,
                expected_return_addr: None,
                actual_return_addr: None,
                hits: 1,
            },
        )
    }

    /// Records one [`ViolationKind::ReturnAddressCorrupted`] at stack
    /// slot `addr`, where `expected` was recorded by [`Self::
    /// record_call`] and `actual` is what [`Self::check_return`] found
    /// there instead. Shares dedup/cap bookkeeping with [`Self::record`]
    /// via [`Self::push_violation`], but builds a [`Violation`] with the
    /// `expected_return_addr`/`actual_return_addr` fields populated
    /// instead of `reason`, since this isn't an access against a
    /// poisoned byte.
    fn record_return_corruption(&self, addr: u32, expected: u32, actual: u32) {
        let pc = self.current_pc;
        if self.ignored_pcs.contains(&pc) {
            return;
        }
        let kind = ViolationKind::ReturnAddressCorrupted;
        let key: ViolationKey = (pc, addr, kind);
        self.push_violation(
            key,
            Violation {
                pc,
                addr,
                size: 4,
                kind,
                reason: None,
                site: None,
                expected_return_addr: Some(expected),
                actual_return_addr: Some(actual),
                hits: 1,
            },
        );
        // `push_violation`'s `bool` is for the per-byte access loops in
        // `check_read`/`check_write`; a return-address check is one whole
        // access already, so there is nothing here to short-circuit.
    }

    /// Shared dedup/cap logic for [`Self::record`]/[`Self::
    /// record_return_corruption`]: bumps an existing entry's `hits` on a
    /// repeat of `key`, otherwise appends `violation` unless the log is
    /// already at [`MAX_VIOLATIONS`], in which case the miss is only
    /// counted (see [`Self::suppressed_count`]).
    ///
    /// Returns whether the violation made it into the log -- `true` for
    /// both an append and a `hits` bump, `false` when it was suppressed
    /// past the cap. [`Self::check_read`]/[`Self::check_write`] need that
    /// answer per byte; see [`Self::check_write`] for why it is a return
    /// value rather than something they observe for themselves.
    fn push_violation(&self, key: ViolationKey, violation: Violation) -> bool {
        // Before the log's cap: a PC first seen after the log is full is a
        // new site all the same. One seen while no debugger was attached
        // is not.
        let pc = violation.pc;
        if self.track_sites
            && self.last_site.replace(Some(pc)) != Some(pc)
            && self.sites.borrow_mut().insert(pc)
            && self.stop_on_new_site
        {
            self.new_sites.borrow_mut().push_back(violation);
            self.new_site_flag.store(true, Ordering::Relaxed);
        }
        let mut index = self.index.borrow_mut();
        let mut violations = self.violations.borrow_mut();
        if let Some(&i) = index.get(&key) {
            violations[i].hits += 1;
            return true;
        }
        if violations.len() >= MAX_VIOLATIONS {
            self.suppressed.set(self.suppressed.get() + 1);
            return false;
        }
        let i = violations.len();
        violations.push(violation);
        index.insert(key, i);
        true
    }

    /// With `on`, a debugger stops at the first violation at each PC (each
    /// site of the report): [`Self::take_new_site`] returns it. The runtime
    /// sets this while a debugger is attached, and clears it otherwise,
    /// which also drops the pending ones: a debugger that attaches later
    /// does not stop at a violation from before.
    pub fn set_stop_on_new_site(&mut self, on: bool) {
        // A run a debugger attaches to tracks its sites from then on, if
        // it did not from its start.
        self.track_sites |= on;
        self.stop_on_new_site = on;
        if !on {
            self.truncate_new_sites(0);
        }
    }

    /// Whether a new-site violation is pending.
    #[cfg(test)]
    fn has_new_site(&self) -> bool {
        !self.new_sites.borrow().is_empty()
    }

    /// The oldest pending first violation at a new PC (see
    /// [`Self::set_stop_on_new_site`]).
    pub fn take_new_site(&self) -> Option<Violation> {
        let mut pending = self.new_sites.borrow_mut();
        let violation = pending.pop_front();
        self.new_site_flag
            .store(!pending.is_empty(), Ordering::Relaxed);
        violation
    }

    /// How many new-site violations are pending: noted before a library
    /// call, for [`Self::truncate_new_sites`] after it.
    pub fn new_sites_len(&self) -> usize {
        self.new_sites.borrow().len()
    }

    /// Drops the pending new-site violations past the first `len`: those
    /// a library call made, which a debugger does not stop at. The ones
    /// pending before the call stay. Their PCs stay in [`Self::sites`]:
    /// a library call's are its vector, where no guest instruction runs.
    pub fn truncate_new_sites(&self, len: usize) {
        let mut pending = self.new_sites.borrow_mut();
        pending.truncate(len);
        self.new_site_flag
            .store(!pending.is_empty(), Ordering::Relaxed);
    }

    /// Set while a new-site violation is pending; shared with the CPU,
    /// which cannot reach the shadow map between instructions.
    pub fn new_site_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.new_site_flag)
    }

    /// Checks one byte about to be read at `addr`, recording an
    /// [`ViolationKind::InvalidRead`] if it's [`ShadowState::
    /// Unaddressable`], or an [`ViolationKind::UninitRead`] if it's
    /// [`ShadowState::Uninit`] and [`Self::report_uninit`] is on --
    /// unless [`Self::clr_dummy_read_pending`] excuses it (issue #222;
    /// note this exemption applies only to `Uninit`, not
    /// `Unaddressable`: a `CLR` through a bad pointer still reports).
    /// `size` is the size in bytes of the whole access this byte is
    /// part of (carried through purely for the [`Violation`]'s own
    /// `size` field/diagnostics, not used to decide anything here).
    /// Returns whether this byte's access was logged as a violation --
    /// see [`Self::check_read`] for what its caller does with that.
    fn check_read_byte(&self, addr: u32, size: u8) -> bool {
        match self.state(addr) {
            ShadowState::Unaddressable => {
                let reason = self.poison_reason(addr);
                if reason == Some(PoisonReason::BelowStackPointer)
                    && self.below_sp_violation_is_within_grace_band(addr)
                {
                    return false;
                }
                self.record(addr, size, ViolationKind::InvalidRead, reason)
            }
            ShadowState::Uninit
                if self.report_uninit
                    && !self.clr_dummy_read_pending.get()
                    && !self.is_movem_dummy_read(addr) =>
            {
                self.record(addr, size, ViolationKind::UninitRead, None)
            }
            ShadowState::Uninit | ShadowState::Valid => false,
        }
    }

    /// Checks and updates one byte about to be written at `addr`,
    /// recording an [`ViolationKind::InvalidWrite`] if it's
    /// [`ShadowState::Unaddressable`] (the write still proceeds -- see
    /// this module's "why violations, not panics" doc), or promoting it
    /// to [`ShadowState::Valid`] if it was [`ShadowState::Uninit`] --
    /// this is what gives free syscall-buffer checking, since host-side
    /// library handlers write guest output buffers through this same
    /// path. `size` is carried through the same way as
    /// [`Self::check_read_byte`]'s.
    ///
    /// A write forgiven by the below-SP grace band (see
    /// [`Self::below_sp_violation_is_within_grace_band`]) heals the byte
    /// to [`ShadowState::Valid`] too, exactly like the ordinary
    /// `Uninit` -> `Valid` promotion below -- see that promotion's own
    /// reasoning. This isn't a special case invented for the grace band;
    /// it follows from what the grace band *is*: a forgiven below-SP
    /// write is never a spurious/accidental access, it's the push
    /// itself (see [`Self::below_sp_violation_is_within_grace_band`]'s
    /// doc -- the run loop can't republish the new SP until the
    /// instruction finishes, so the store lands at an address the
    /// shadow map still believes is below SP). That byte now holds a
    /// real value a real instruction just wrote, so it should read back
    /// as `Valid`. Leaving it poisoned instead -- which is what this
    /// code did before issue #68 -- means the value a `JSR`/`MOVEM`
    /// push just wrote is subsequently treated as never-written, so any
    /// later legitimate read of it (most commonly the matching `RTS`)
    /// reports a false [`ViolationKind::UninitRead`] once
    /// [`Self::report_uninit`] is on. This was one of the two bugs that
    /// made turning `report_uninit` on for real binaries produce tens of
    /// thousands of false positives -- see this module's "turning
    /// `report_uninit` on for real" doc.
    /// Returns whether this byte's access was logged as a violation --
    /// see [`Self::check_write`] for what its caller does with that.
    fn check_write_byte(&mut self, addr: u32, size: u8) -> bool {
        match self.state(addr) {
            ShadowState::Unaddressable => {
                let reason = self.poison_reason(addr);
                if reason == Some(PoisonReason::BelowStackPointer)
                    && self.below_sp_violation_is_within_grace_band(addr)
                {
                    if let Some(slot) = self.slot_mut(addr) {
                        *slot = VALID_BYTE;
                    }
                    return false;
                }
                self.record(addr, size, ViolationKind::InvalidWrite, reason)
            }
            ShadowState::Uninit => {
                if let Some(slot) = self.slot_mut(addr) {
                    *slot = VALID_BYTE;
                }
                false
            }
            ShadowState::Valid => false,
        }
    }

    /// Whether a below-stack-pointer poison at `addr` should be
    /// forgiven because it falls in the grace band just under the
    /// tracked stack pointer.
    ///
    /// This exists because of an ordering problem that is structural,
    /// not incidental: **every stack push writes below the current
    /// stack pointer by definition.** `move.l d0,-(sp)` decrements A7
    /// as part of the store, and `MOVEM`/`LINK`/`JSR` do the same, so
    /// the store lands at an address the shadow map still believes is
    /// below SP -- the run loop cannot republish the new SP until the
    /// instruction has finished. Poisoning strictly below the last-seen
    /// SP therefore reports a violation for every single subroutine
    /// call and register save a normal program makes; running
    /// `fixtures/hello` (which does nothing but one `PutStr`) produced
    /// exactly that before this band existed.
    ///
    /// The band is [`BELOW_SP_GRACE_BYTES`] wide, which comfortably
    /// covers the largest push any one instruction can perform
    /// (`fmovem.x fp0-fp7,-(sp)` moves 96 bytes). Accesses further
    /// below SP than that are still reported, which is the bug class
    /// worth catching: a released stack frame being read after the fact,
    /// or a wild pointer well past the live stack. valgrind takes the
    /// same approach for the same reason.
    ///
    /// The check is `O(1)` and only runs once a byte has *already* been
    /// found poisoned, so it costs nothing on the hot path.
    fn below_sp_violation_is_within_grace_band(&self, addr: u32) -> bool {
        let Some(region) = self.stack else {
            return false;
        };
        let Some(sp) = region.sp else {
            return false;
        };
        addr < sp && sp - addr <= BELOW_SP_GRACE_BYTES
    }

    /// Checks every byte of a `size`-byte access starting at `addr`
    /// before it happens, for a read. A 2- or 4-byte access straddling
    /// into a poisoned range is caught even if its first byte is fine
    /// -- see this module's doc on multi-byte accesses. Takes `&self`
    /// -- see this struct's "interior mutability" doc, and
    /// [`crate::memory::AddressSpace::read_u8`]'s signature this
    /// ultimately serves.
    pub(crate) fn check_read(&self, addr: u32, size: u8) {
        // Stop at the first byte that reports. A 4-byte access running
        // into a redzone would otherwise log four violations at four
        // consecutive addresses -- they all describe one access and one
        // bug, and the dedup key is (pc, addr, kind), so the per-byte
        // addresses defeat deduplication precisely when it is most
        // wanted. Reporting the first offending byte keeps the address
        // in the message the one a reader can act on.
        for i in 0..u32::from(size) {
            if self.check_read_byte(addr.wrapping_add(i), size) {
                return;
            }
        }
    }

    /// Checks and updates every byte of a `size`-byte access starting
    /// at `addr`, for a write.
    pub(crate) fn check_write(&mut self, addr: u32, size: u8) {
        // As `check_read`: report at most once per access. Every byte is
        // still *visited*, because a write has to heal each `Uninit`
        // byte it covers even after one of them has reported.
        //
        // "Did that byte report?" comes back from `check_write_byte`
        // itself (and `check_read_byte`, for the read path) rather than
        // being inferred from a before/after `violation_count()`, which
        // is what both loops used to do and is the other half of issue
        // #95's 75x slowdown: `violation_count` *sums* `hits` across the
        // whole log, so once the log filled up, every byte of every
        // violating access walked 1000 entries twice. A program that
        // trips a lot of violations pays for the log it has already
        // built, quadratically, which is exactly when a sanitized run
        // needs to stay usable. Measured on a 400,000-byte
        // use-after-free loop: 1.33s before, 0.03s after, byte-identical
        // output.
        let mut reported = false;
        for i in 0..u32::from(size) {
            if reported {
                self.heal_uninit_byte(addr.wrapping_add(i));
            } else {
                reported = self.check_write_byte(addr.wrapping_add(i), size);
            }
        }
    }

    /// Propagates shadow state for a `len`-byte native copy from `[src,
    /// src + len)` to `[dest, dest + len)` -- for a handler
    /// (`CopyMem`/`CopyMemQuick`) that only moves bytes and never looks
    /// at their values (issue #232). The caller is expected to pair
    /// this with its own unchecked value copy ([`crate::memory::
    /// FlatMemory::peek_u8`]/[`crate::memory::FlatMemory::poke_u8`]):
    /// this method is the *only* shadow bookkeeping for that access,
    /// not an addition to the checked read/write path.
    ///
    /// Each destination byte ends up in exactly the source byte's
    /// state: a [`ShadowState::Uninit`] source byte makes the
    /// destination `Uninit` too, not the `Valid` an ordinary checked
    /// write would promote it to. That distinction is the entire point
    /// -- a `realloc`-style copy of a half-filled buffer must not turn
    /// its unwritten tail into bytes that read as initialized, or a
    /// later genuine use of that tail (now at a new address) would go
    /// uncaught. No violation is reported for an `Uninit` (or `Valid`)
    /// source: that silence is exactly what this method exists to
    /// provide -- see the issue for why reporting here, on every byte
    /// a copy merely moves without ever reading its value, buries the
    /// real reports.
    ///
    /// A [`ShadowState::Unaddressable`] source byte still reports an
    /// `InvalidRead` (the below-SP grace band applies the same way
    /// [`Self::check_read_byte`] applies it): copying *from* a bad
    /// pointer -- a use-after-free, say -- is a real bug this
    /// exemption doesn't excuse, the same `Uninit`/`Unaddressable`
    /// distinction the `CLR` dummy-read exemption draws (issue #222).
    /// The destination byte for a reported source still ends up
    /// `Valid`: there is nothing meaningful to propagate from a bad
    /// read, and a write this runtime doesn't refuse outright always
    /// still proceeds (see this module's "why violations, not panics"
    /// doc).
    ///
    /// The destination is checked as a write (issue #655): a destination
    /// byte that is `Unaddressable` (a redzone, a freed block, below the
    /// stack pointer) reports an `InvalidWrite`, once per contiguous run,
    /// and stays poisoned instead of taking the source's state; the
    /// below-SP grace band forgives it as it does an ordinary write. The
    /// new states are all taken from the sources before any is written,
    /// so overlapping ranges propagate correctly.
    ///
    /// Reports at most once per *contiguous* run of `Unaddressable`
    /// source bytes, at the run's first address -- not once per byte.
    /// [`Self::check_read`]'s own "report the first offending byte"
    /// convention assumes an access of at most 4 bytes, where `(pc,
    /// addr, kind)` deduplication naturally collapses repeats; a
    /// `CopyMem` can be arbitrarily large, so deduplicating by address
    /// alone would log one violation per poisoned byte instead of one
    /// per incident. A later, separate `Unaddressable` run further
    /// along the same copy still reports again -- this collapses
    /// repeats within one bad region, it doesn't cap the whole call to
    /// one report.
    pub(crate) fn copy_range(&mut self, src: u32, dest: u32, len: u32) {
        // The source pass: what each destination byte becomes, from the
        // source's states as they are *before* anything is written (the
        // ranges may overlap, as with a `memmove`-style `CopyMem`), and the
        // reports for bad source bytes.
        let mut new_bytes = Vec::with_capacity(len as usize);
        let mut in_unaddressable_run = false;
        for i in 0..len {
            let s = src.wrapping_add(i);
            new_bytes.push(match self.state(s) {
                ShadowState::Unaddressable => {
                    let reason = self.poison_reason(s);
                    let within_grace = reason == Some(PoisonReason::BelowStackPointer)
                        && self.below_sp_violation_is_within_grace_band(s);
                    if !within_grace && !in_unaddressable_run {
                        self.record(s, 1, ViolationKind::InvalidRead, reason);
                    }
                    in_unaddressable_run = true;
                    VALID_BYTE
                }
                ShadowState::Uninit => {
                    in_unaddressable_run = false;
                    UNINIT_BYTE
                }
                ShadowState::Valid => {
                    in_unaddressable_run = false;
                    VALID_BYTE
                }
            });
        }
        // The destination pass. A byte that is `Unaddressable` (a redzone, a
        // freed block, below the stack pointer) is a write the program must
        // not make: it reports an `InvalidWrite`, once per contiguous run
        // like the source side, and keeps its poison, so the next access to
        // it is caught too. (This used to overwrite it, which hid every
        // overflow made through `CopyMem`; issue #655.) The below-SP grace
        // band forgives the write, as it does for an ordinary one, and the
        // byte then takes the copied state.
        let mut in_unaddressable_run = false;
        for (i, new_byte) in new_bytes.into_iter().enumerate() {
            let d = dest.wrapping_add(i as u32);
            if self.state(d) == ShadowState::Unaddressable {
                let reason = self.poison_reason(d);
                let within_grace = reason == Some(PoisonReason::BelowStackPointer)
                    && self.below_sp_violation_is_within_grace_band(d);
                if within_grace {
                    in_unaddressable_run = false;
                } else {
                    if !in_unaddressable_run {
                        self.record(d, 1, ViolationKind::InvalidWrite, reason);
                    }
                    in_unaddressable_run = true;
                    continue;
                }
            } else {
                in_unaddressable_run = false;
            }
            if let Some(slot) = self.slot_mut(d) {
                *slot = new_byte;
            }
        }
    }

    /// Promotes a single `Uninit` byte to `Valid` without any checking
    /// -- the tail of a write whose violation has already been
    /// reported. See [`Self::check_write`].
    fn heal_uninit_byte(&mut self, addr: u32) {
        if self.state(addr) == ShadowState::Uninit
            && let Some(slot) = self.slot_mut(addr)
        {
            *slot = VALID_BYTE;
        }
    }

    /// Begins tracking the guest stack, poisoning `[stack_base, sp)` as
    /// [`PoisonReason::BelowStackPointer`] (the region below the
    /// initial SP is exactly as dead as any subsequent access below a
    /// later SP -- see this module's "stack-pointer tracking" doc).
    /// `stack_base`/`stack_top` are remembered for every future call to
    /// [`Self::update_stack_pointer`], which needs them both to compute
    /// deltas and to detect the SP leaving the region entirely.
    ///
    /// If `sp` itself is outside `[stack_base, stack_top]`, no
    /// poisoning happens and tracking starts in the same "suspended"
    /// state [`Self::update_stack_pointer`] would put it in for any
    /// other out-of-region SP -- there's nothing unusual about a task
    /// being constructed with its stack pointer not yet inside what
    /// will become its tracked region.
    pub fn begin_stack_tracking(&mut self, stack_base: u32, stack_top: u32, sp: u32) {
        let in_region = stack_base <= sp && sp <= stack_top;
        if in_region {
            self.poison_below_sp(stack_base, sp);
        }
        self.stack = Some(StackRegion {
            base: stack_base,
            top: stack_top,
            sp: in_region.then_some(sp),
        });
    }

    /// Marks `[stack_base, sp)` [`PoisonReason::BelowStackPointer`] --
    /// the poisoning half shared by [`Self::begin_stack_tracking`] and
    /// every place that re-establishes a baseline (a resume in
    /// [`Self::update_stack_pointer`], or a fresh region in
    /// [`Self::reset_stack_tracking`]). A no-op if `sp <= stack_base`
    /// (an empty stack has nothing below its pointer yet to poison).
    fn poison_below_sp(&mut self, stack_base: u32, sp: u32) {
        if sp > stack_base {
            self.mark_unaddressable(stack_base, sp - stack_base, PoisonReason::BelowStackPointer);
        }
    }

    /// Clears every byte of `[base, top]` (inclusive, as
    /// [`StackRegion::top`] is stored) back to [`ShadowState::Valid`],
    /// wiping out any [`PoisonReason::BelowStackPointer`] poison left
    /// over from tracking that region. Used when tracking stops caring
    /// about a stack region (a `StackSwap`-driven
    /// [`Self::reset_stack_tracking`], or the generic suspend path in
    /// [`Self::update_stack_pointer`]) -- see this module's "stack-
    /// pointer tracking" doc for why leaving stale poison behind is
    /// worse than having no claim on the region at all.
    ///
    /// The region is `[base, top)`: `top` is `tc_SPUpper` (and `StackSwap`'s
    /// `stk_Upper`), one past the last
    /// stack byte, and the tracker never poisons that byte (the SP reaching
    /// it poisons up to but not including it), so it is not cleared: it
    /// belongs to whatever follows the stack, and clearing it would erase a
    /// redzone byte of the next heap block. `top` may be `u32::MAX` (an empty
    /// map's nominal upper bound); [`Self::clamp_range`] (via
    /// [`Self::mark_valid`]) clamps to the map's real length regardless.
    fn clear_stack_region(&mut self, base: u32, top: u32) {
        let len = top.saturating_sub(base);
        self.mark_valid(base, len);
    }

    /// Updates the tracked stack pointer to `sp`, called once per
    /// instruction by the run loop. Does nothing if [`Self::
    /// begin_stack_tracking`] hasn't been called. See this module's
    /// "stack-pointer tracking" doc for the full design rationale;
    /// summary:
    ///
    /// - Unchanged SP (the overwhelmingly common case): does nothing
    ///   beyond the one comparison that detects this.
    /// - SP decreased (stack grew): promotes whichever bytes of
    ///   `[sp, old_sp)` are still [`ShadowState::Unaddressable`] to
    ///   [`ShadowState::Uninit`], leaving any byte already
    ///   [`ShadowState::Valid`] alone (see [`Self::
    ///   promote_unaddressable_to_uninit`]).
    /// - SP increased (stack shrank): marks `[old_sp, sp)`
    ///   [`PoisonReason::BelowStackPointer`].
    /// - New SP outside `[stack_base, stack_top]`: suspends tracking --
    ///   no report -- but first clears the stale
    ///   [`PoisonReason::BelowStackPointer`] poison over the whole
    ///   previously-tracked region and empties the shadow call stack,
    ///   so neither becomes a landmine for whatever guest addresses get
    ///   reused next (see this module's "stack-pointer tracking" and
    ///   "shadow call stack" docs -- this is the generic path;
    ///   [`Self::reset_stack_tracking`] is the direct one `StackSwap`
    ///   itself uses). This is the normal case for supervisor-mode
    ///   execution (or any other unforeseen route the SP takes outside
    ///   the tracked region), not a bug.
    /// - New SP back inside `[stack_base, stack_top]` after being
    ///   suspended: resumes tracking, adopting `sp` as the new baseline
    ///   and re-poisoning `[stack_base, sp)` exactly as
    ///   [`Self::begin_stack_tracking`] would, so detection actually
    ///   comes back instead of staying silently off for the rest of the
    ///   run.
    pub fn update_stack_pointer(&mut self, sp: u32) {
        // A `Supervisor()` routine is over once its `RTE` has popped the
        // frame, wherever that `RTE` landed (see `begin_supervisor`).
        while self
            .supervisor_limits
            .last()
            .is_some_and(|&limit| sp >= limit)
        {
            self.supervisor_limits.pop();
        }
        let Some(region) = self.stack else {
            return;
        };
        if region.sp == Some(sp) {
            return; // hot path: nothing moved.
        }
        let StackRegion {
            base,
            top,
            sp: last_sp,
        } = region;
        let in_region = base <= sp && sp <= top;
        match last_sp {
            Some(old_sp) => {
                if !in_region {
                    // Leaving the region we were tracking: nothing else
                    // ever lives inside a stack region (see
                    // reset_stack_tracking's doc), so retracting every
                    // claim over it -- the poison and the call frames
                    // recorded against it -- is always safe, and leaving
                    // either behind is exactly the stale-claim bug this
                    // module's docs describe.
                    self.clear_stack_region(base, top);
                    self.call_stack.clear();
                    self.stack = Some(StackRegion {
                        base,
                        top,
                        sp: None,
                    });
                    return;
                }
                // Both old_sp and sp are within [base, top] here, so
                // the ranges marked below are too -- no separate clamp
                // needed (mark_uninit/mark_unaddressable also clamp to
                // the map's own bounds regardless; see clamp_range).
                if sp < old_sp {
                    // Promote, don't blanket-mark -- see
                    // promote_unaddressable_to_uninit's doc and this
                    // module's "stack-pointer tracking" doc for why a
                    // plain mark_uninit here would clobber bytes the
                    // instruction that just moved SP already wrote.
                    self.promote_unaddressable_to_uninit(sp, old_sp - sp);
                } else {
                    self.mark_unaddressable(old_sp, sp - old_sp, PoisonReason::BelowStackPointer);
                }
                self.stack = Some(StackRegion {
                    base,
                    top,
                    sp: Some(sp),
                });
            }
            None => {
                if in_region {
                    // Resuming: re-establish poisoning from the new
                    // baseline rather than adopting it with a silent,
                    // permanently-blind shadow map (see this module's
                    // "stack-pointer tracking" doc).
                    self.poison_below_sp(base, sp);
                    self.stack = Some(StackRegion {
                        base,
                        top,
                        sp: Some(sp),
                    });
                }
                // else: still outside the tracked region, remain
                // suspended.
            }
        }
    }

    /// Tears down tracking of whatever stack region was previously
    /// tracked (if any) and begins tracking a brand new one from `sp` --
    /// the operation `exec.library`'s `StackSwap` handler
    /// ([`crate::exectask`]'s `stack_swap_handler`) needs right after it
    /// finishes swapping a task onto a different stack.
    ///
    /// This exists as a distinct entry point rather than relying on
    /// [`Self::update_stack_pointer`]'s generic "SP left the region"
    /// path because a `StackSwap` is a *known*, atomic switch, not an
    /// SP that gradually wanders off: the handler teleports `A7`
    /// straight from the old stack to the new one in a single step (see
    /// `exectask.rs`'s `StackSwap` doc), so there is no sequence of
    /// per-instruction [`Self::update_stack_pointer`] calls that would
    /// ever ask this module to notice the old region being abandoned --
    /// only calls describing the *new* stack, which
    /// [`Self::update_stack_pointer`] would otherwise happily (and
    /// wrongly) treat as ordinary growth/shrinkage of whatever region it
    /// still thinks is live, or -- if the new stack happens to fall
    /// entirely outside the old tracked bounds -- as an ordinary
    /// suspend, leaving the *old* stack's poison and call frames
    /// dangling until the generic path (never called again for that
    /// region) would have cleaned them up. Calling this directly the
    /// moment the swap completes cleans up eagerly instead of relying on
    /// that coincidence.
    ///
    /// Concretely:
    ///
    /// 1. Clears the stale [`PoisonReason::BelowStackPointer`] poison
    ///    over the *entire* previously-tracked `[base, top]`, not just
    ///    the sub-range that happened to be poisoned at the moment of
    ///    the switch. A narrower "precise" clear (say, just
    ///    `[base, last_seen_sp)`) would be just as correct -- this
    ///    module's own stack-tracking machinery never poisons anything
    ///    else inside a stack region -- but would need to thread the
    ///    last-seen SP through here for no real benefit: **nothing else
    ///    ever lives inside `[base, top]`**. A stack region is
    ///    exclusively reserved for one task's frames; it is never shared
    ///    with the heap allocator's redzones or any other bookkeeping
    ///    this module tracks, so a blanket clear over the whole region
    ///    can never accidentally un-poison something unrelated that
    ///    happens to overlap it. The extra byte-writes this costs are
    ///    `O(stack region)`, but only on a stack switch -- a handful of
    ///    times per run (`sc`, the motivating case below, does it four
    ///    times for a whole compile), nothing like the per-instruction
    ///    frequency [`Self::update_stack_pointer`] itself has to stay
    ///    `O(1)` for.
    /// 2. Clears the shadow call stack entirely -- see this module's
    ///    "shadow call stack" doc for why a frame recorded against an
    ///    abandoned stack is a landmine (a future slot-address
    ///    collision with the new stack), not a merely-stale-but-harmless
    ///    entry.
    /// 3. Begins tracking `[stack_base, stack_top]` from `sp`, via
    ///    [`Self::begin_stack_tracking`] (shared, not duplicated: both
    ///    ultimately just need to poison `[stack_base, sp)` and record
    ///    the new region as current).
    ///
    /// Two concrete bugs motivated this, both filed against the same
    /// `StackSwap` gap: `fixtures/stacktest`'s `pushret` case already
    /// established that a *never-recorded* frame (a computed jump) must
    /// not be flagged; this closes the sibling failure mode, a frame
    /// that *was* legitimately recorded and then outlived the stack it
    /// was recorded on. And running the real SAS/C `sc` compiler under
    /// `--sanitize` hit both halves of this at once -- `sc` calls
    /// `StackSwap` onto its own larger heap-allocated stack and back,
    /// which produced both a `ReturnAddressCorrupted` false positive
    /// (the call-stack half) and stray below-SP read/write reports
    /// against the abandoned original stack (the poison half) -- see
    /// this module's top-of-file "stack-pointer tracking" doc for that
    /// half's own detailed writeup.
    pub fn reset_stack_tracking(&mut self, stack_base: u32, stack_top: u32, sp: u32) {
        if let Some(old) = self.stack {
            self.clear_stack_region(old.base, old.top);
        }
        self.call_stack.clear();
        self.begin_stack_tracking(stack_base, stack_top, sp);
    }

    /// Records a subroutine call whose `JSR` just pushed `return_addr`
    /// at guest address `slot_sp` (i.e. `slot_sp` is the SP immediately
    /// after the push). See this module's "shadow call stack" doc.
    ///
    /// Before pushing the new frame, discards every previously recorded
    /// frame whose slot lies below `slot_sp` -- that space has since
    /// been reclaimed (by any means; see the module doc's
    /// reconciliation rule), so those frames could never be validly
    /// returned to and would otherwise sit in the log forever.
    ///
    /// If this would exceed [`MAX_CALL_STACK_DEPTH`], the oldest
    /// (outermost) frame is dropped to make room, and [`Self::
    /// dropped_call_frames`]'s count is incremented -- see
    /// [`MAX_CALL_STACK_DEPTH`]'s doc for why the oldest, not the
    /// newest, is the one sacrificed.
    pub fn record_call(&mut self, slot_sp: u32, return_addr: u32) {
        self.call_stack.retain(|f| f.slot_sp >= slot_sp);
        self.call_stack.push_back(CallFrame {
            slot_sp,
            return_addr,
        });
        if self.call_stack.len() > MAX_CALL_STACK_DEPTH {
            self.call_stack.pop_front();
            self.dropped_call_frames += 1;
        }
    }

    /// Validates a return: `sp` is the stack pointer the `RTS` (or
    /// equivalent) is returning with, `actual_return_addr` is the
    /// address it actually jumped to (read from the stack slot at
    /// `sp`... or wherever it isn't). See this module's "shadow call
    /// stack" doc for the full reconciliation rule this implements;
    /// summary:
    ///
    /// 1. Discards every recorded frame whose slot lies below `sp` --
    ///    already unwound, by any means, since that's exactly the
    ///    region [`Self::update_stack_pointer`] would also now consider
    ///    dead.
    /// 2. If what's left has a top frame whose slot is *exactly* `sp`,
    ///    this return is popping that frame: compares the recorded
    ///    return address against `actual_return_addr` and reports
    ///    [`ViolationKind::ReturnAddressCorrupted`] on a mismatch, then
    ///    removes the frame either way (it's been consumed).
    /// 3. Otherwise -- no frame recorded for this exact slot -- reports
    ///    nothing. This is not a gap: it's what makes computed jumps
    ///    (`move.l #target,-(sp) / rts`) and volamos's own
    ///    process-startup return address (which no `JSR` ever pushed)
    ///    non-findings instead of false positives.
    ///
    /// Step 2 is skipped when step 1 discarded anything. Every ordinary
    /// return, library calls included, retires its own frame here, so a
    /// frame left below `sp` means this return ends a non-local exit:
    /// `longjmp` restoring `setjmp`'s SP and returning through the slot
    /// `setjmp`'s own `JSR` used. A later call from the same frame can
    /// have pushed its return address at that very slot, and its frame is
    /// still recorded there, so comparing would report the unwinder's
    /// legitimate rewrite of the slot as corruption (seen on gcc's
    /// `20210505-1.c` torture test). The frame is retired unchecked
    /// instead; a return address smashed while every callee returned
    /// normally still discards nothing and is still caught.
    pub fn check_return(&mut self, sp: u32, actual_return_addr: u32) {
        let recorded = self.call_stack.len();
        self.call_stack.retain(|f| f.slot_sp >= sp);
        let unwound = self.call_stack.len() != recorded;
        let Some(&top) = self.call_stack.back() else {
            return;
        };
        if top.slot_sp != sp {
            return;
        }
        self.call_stack.pop_back();
        if !unwound && top.return_addr != actual_return_addr {
            self.record_return_corruption(sp, top.return_addr, actual_return_addr);
        }
    }

    /// How many call frames [`Self::record_call`] has discarded because
    /// the shadow call stack was already at [`MAX_CALL_STACK_DEPTH`] --
    /// surfaced so a report can say "N frames were never checked"
    /// instead of implying a false all-clear for very deep recursion.
    pub fn dropped_call_frames(&self) -> u64 {
        self.dropped_call_frames
    }

    /// Silences every future violation attributed to `pc` -- i.e. one
    /// whose [`Violation::pc`] would equal `pc` (see this module's "PC
    /// attribution" doc for what that means for a host-side library
    /// handler's access). Meant for a developer who has already looked
    /// at a reported site and confirmed it isn't a bug: repeat the run
    /// with the site ignored, instead of wading through the same report
    /// again.
    ///
    /// This is deliberately a small, per-invocation mechanism, not a
    /// valgrind-style suppression *file* -- see this module's "turning
    /// `report_uninit` on for real" doc above for why issue #68 chose
    /// this over a file. `ignore_pc` can be called repeatedly to
    /// suppress more than one PC; there's no way to un-ignore one short
    /// of starting a fresh [`ShadowMap`], which matches how this is
    /// meant to be used (decided once, for the rest of one run).
    ///
    /// Already-recorded violations at `pc` are **not** retroactively
    /// removed from [`Self::violations`] -- only [`Self::record`]/
    /// [`Self::record_return_corruption`] consult the ignore set, and
    /// they only run when a *new* violation is about to be logged. In
    /// practice this doesn't matter: callers are expected to set up
    /// their ignore list before a run (or before the interesting part of
    /// one) starts, not mid-run against a log they've already printed.
    /// ([`Self::forget_violations_in`] is the one thing that does remove
    /// recorded violations, for a PC *range* that is only known after the
    /// run -- a `--cpu-library`'s own code.)
    pub fn ignore_pc(&mut self, pc: u32) {
        self.ignored_pcs.insert(pc);
    }

    /// A human-readable multi-line report of every recorded violation,
    /// suitable for printing to stderr after a `--sanitize` run. Empty
    /// when [`Self::violation_count`] is `0`.
    ///
    /// Rolled up **by PC**, not unconditionally one line per
    /// deduplicated `(pc, addr, kind)` entry -- see this module's
    /// "turning `report_uninit` on for real" doc for the measurement
    /// that made this necessary: a single instruction that scans a
    /// table (a loop over `n` distinct addresses) produces `n` distinct
    /// dedup keys, since the address is part of the key, even though
    /// it's one call site and, realistically, one bug. Real PhxAss
    /// output had ~6 distinct PCs behind 574 flat violation entries; a
    /// flat listing is a wall of near-identical lines for what's really
    /// a handful of things to look at.
    ///
    /// **The rollup is conditional, not blanket**, because collapsing
    /// *every* group loses real information for the common case where a
    /// PC only produced a few violations: a
    /// [`ViolationKind::ReturnAddressCorrupted`] carries `expected`/
    /// `actual` addresses that are the entire point of the report ("your
    /// buffer overflowed with ASCII `AAAA`" lives only in those two
    /// numbers), and even for the other kinds, printing "N invalid reads
    /// at addresses X-Y" for `N == 1` or `2` is strictly less useful
    /// than just showing the one or two lines. So within each PC, this
    /// first sub-groups entries by `(kind, size, reason)` -- everything
    /// a [`Violation`] carries except `addr`/`hits`/the return-address
    /// fields, i.e. what actually makes two entries "the same finding at
    /// a different address" rather than two unrelated findings that
    /// happen to share a PC -- and only *that* cluster collapses into
    /// one aggregate summary line, and only if:
    ///
    /// - its kind isn't [`ViolationKind::ReturnAddressCorrupted`] (that
    ///   kind's diagnostic value is the two addresses, which don't
    ///   aggregate into anything meaningful -- every entry is always
    ///   printed in full, regardless of how many share a PC), and
    /// - it has more than [`ROLLUP_COLLAPSE_THRESHOLD`] distinct
    ///   (already-deduplicated) entries.
    ///
    /// A cluster that doesn't meet both conditions prints each of its
    /// entries individually, using [`Violation`]'s own `Display` (the
    /// same per-line format this module used before issue #68's
    /// rollup), so a small number of high-information violations reads
    /// exactly as it always has. A cluster that does collapses to one
    /// line: the total hit count, a description mirroring
    /// [`Violation`]'s own phrasing but pluralized by that count, and
    /// the address range the cluster's entries span (a single address,
    /// not a degenerate `X-X` range, when they're all the same one).
    /// This is the rule that produces this module's `PC 0x0000e14a: 568
    /// uninitialized 4-byte reads, addresses 0x00038068-0x0003a3d8`-
    /// style output for the PhxAss table-walk case, while still printing
    /// `return address corrupted at stack slot ...: expected ..., found
    /// ... from PC ...` in full for a single stack-smash violation.
    ///
    /// Grouping happens on every call rather than being tracked
    /// incrementally as violations are recorded, same tradeoff [`Self::
    /// violations`] already makes: this runs once, after a run finishes,
    /// not on any hot path, so the O(sites x entries-per-site) grouping
    /// work (bounded by [`MAX_VIOLATIONS`] regardless) costs nothing
    /// that matters.
    pub fn report(&self) -> String {
        self.report_with(|_| None)
    }

    /// As [`Self::report`], but annotating each site with a
    /// human-readable source location when `resolve` can supply one for
    /// its PC -- `"file.c:42"` or `"Do_Law+0x12"` (see
    /// `crate::loader`'s debug-info lookup).
    ///
    /// Taking a closure rather than reaching for the information keeps
    /// this module free of any dependency on the loader or on how a
    /// program was loaded: a shadow map knows PCs, and nothing about
    /// hunks, load addresses or debug hunks. The CLI, which has all of
    /// that, supplies the mapping. `resolve` returning `None` (the
    /// default via [`Self::report`]) simply prints the address alone,
    /// exactly as before this existed.
    pub fn report_with(&self, resolve: impl Fn(u32) -> Option<String>) -> String {
        use std::fmt::Write as _;

        let violations = self.violations.borrow();
        if violations.is_empty() {
            return String::new();
        }

        // Group by PC, preserving first-seen order (the same order
        // `violations` -- and therefore `sites` -- is already in).
        let mut sites: Vec<(u32, Vec<&Violation>)> = Vec::new();
        for v in violations.iter() {
            match sites.iter_mut().find(|(pc, _)| *pc == v.pc) {
                Some((_, vs)) => vs.push(v),
                None => sites.push((v.pc, vec![v])),
            }
        }

        let total: u64 = violations.iter().map(|v| v.hits).sum();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "sanitizer: {} site(s), {total} violation(s):",
            sites.len()
        );

        for (pc, vs) in &sites {
            // Sub-group this site's entries by (kind, size, reason) --
            // what actually distinguishes one finding from another once
            // the address (which can legitimately vary a lot for one
            // site -- the table-walk case) is set aside.
            let mut clusters: Vec<Vec<&Violation>> = Vec::new();
            for v in vs {
                match clusters.iter_mut().find(|c| {
                    let first = c[0];
                    first.kind == v.kind
                        && first.size == v.size
                        && first.reason == v.reason
                        && first.site == v.site
                }) {
                    Some(c) => c.push(v),
                    None => clusters.push(vec![v]),
                }
            }

            for cluster in &clusters {
                let kind = cluster[0].kind;
                let collapse = kind != ViolationKind::ReturnAddressCorrupted
                    && cluster.len() > ROLLUP_COLLAPSE_THRESHOLD;
                if collapse {
                    let count: u64 = cluster.iter().map(|v| v.hits).sum();
                    let min_addr = cluster.iter().map(|v| v.addr).min().unwrap_or(0);
                    let max_addr = cluster.iter().map(|v| v.addr).max().unwrap_or(0);
                    let _ = writeln!(
                        out,
                        "  PC {pc:#010x}{}: {}",
                        location_suffix(&resolve, *pc),
                        describe_cluster(
                            kind,
                            cluster[0].size,
                            cluster[0].reason,
                            cluster[0].site,
                            count,
                            min_addr,
                            max_addr
                        )
                    );
                } else {
                    for v in cluster {
                        let _ = writeln!(out, "  {v}{}", location_suffix(&resolve, v.pc));
                    }
                }
            }
        }

        let suppressed = self.suppressed.get();
        if suppressed > 0 {
            let _ = writeln!(
                out,
                "  ... and {suppressed} further violation(s) suppressed (log cap {MAX_VIOLATIONS})"
            );
        }
        out
    }
}

/// Renders a resolved source location as the ` (at ...)` suffix
/// [`ShadowMap::report_with`] appends to a site's line, or an empty
/// string when the resolver has nothing for that PC.
///
/// Appended rather than substituted: the raw PC stays in the message
/// even when a location is known, because the address is what you need
/// to find the instruction in a disassembly, and a `file:line` from
/// sparse debug info points at the *statement*, not necessarily the
/// exact instruction within it.
fn location_suffix(resolve: &impl Fn(u32) -> Option<String>, pc: u32) -> String {
    match resolve(pc) {
        Some(loc) => format!(" (at {loc})"),
        None => String::new(),
    }
}

/// The minimum number of distinct (already-deduplicated) violations a
/// single `(pc, kind, size, reason)` cluster must have before
/// [`ShadowMap::report`] collapses it into one aggregate summary line
/// instead of listing every entry individually -- see that method's own
/// doc for the full rule (and why [`ViolationKind::
/// ReturnAddressCorrupted`] is never collapsed regardless of this
/// threshold). Small enough that the PhxAss 568-address table walk this
/// was built for still collapses by a wide margin, large enough that a
/// PC producing two or three genuinely-worth-reading violations (the
/// overwhelmingly common shape for every fixture and real binary this
/// was measured against, per issue #68) still gets to show them in full.
const ROLLUP_COLLAPSE_THRESHOLD: usize = 3;

/// Renders one `(kind, size, reason)` cluster of violations sharing a PC
/// as [`ShadowMap::report`]'s aggregate summary line, e.g. `"568
/// uninitialized 4-byte reads, addresses 0x00038068-0x0003a3d8"` or `"4
/// invalid 1-byte writes (heap redzone), addresses 0x00002ee0-
/// 0x00002ee3"` -- singular wording and a single address (not a
/// degenerate `X-X` range) when `min_addr == max_addr`, mirroring
/// [`Violation`]'s own `Display` phrasing but aggregated over `count`
/// instead of a single access. Never called for
/// [`ViolationKind::ReturnAddressCorrupted`] -- see [`ShadowMap::
/// report`]'s doc for why that kind is always printed per-entry instead.
fn describe_cluster(
    kind: ViolationKind,
    size: u8,
    reason: Option<PoisonReason>,
    site: Option<AccessSite>,
    count: u64,
    min_addr: u32,
    max_addr: u32,
) -> String {
    use std::fmt::Write as _;

    debug_assert_ne!(
        kind,
        ViolationKind::ReturnAddressCorrupted,
        "ReturnAddressCorrupted must never be collapsed -- see report()'s doc"
    );

    let mut s = String::new();
    let access = match kind {
        ViolationKind::InvalidRead | ViolationKind::InvalidWrite => "invalid",
        ViolationKind::UninitRead => "uninitialized",
        ViolationKind::ReturnAddressCorrupted => "corrupted",
    };
    let verb = match kind {
        ViolationKind::InvalidRead | ViolationKind::UninitRead => "read",
        ViolationKind::InvalidWrite => "write",
        ViolationKind::ReturnAddressCorrupted => "return",
    };
    let verb = if count == 1 {
        verb.to_string()
    } else {
        format!("{verb}s")
    };
    let _ = write!(s, "{count} {access} {size}-byte {verb}");
    if let Some(reason) = reason {
        let _ = write!(s, " ({reason})");
    }
    if let Some(site) = site {
        let _ = write!(s, " ({site})");
    }
    if min_addr == max_addr {
        let _ = write!(s, ", address {min_addr:#010x}");
    } else {
        let _ = write!(s, ", addresses {min_addr:#010x}-{max_addr:#010x}");
    }
    s
}

impl fmt::Display for ShadowMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.report())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_is_valid_and_a_clean_run_reports_nothing() {
        let mut shadow = ShadowMap::new(16);
        shadow.check_read(0, 1);
        shadow.check_write(4, 4);
        shadow.check_read(15, 1);
        assert_eq!(shadow.violation_count(), 0);
        assert!(shadow.violations().is_empty());
        assert_eq!(shadow.report(), "");
    }

    #[test]
    fn redzone_read_is_a_violation_with_the_right_reason() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(8, 4, PoisonReason::Redzone);

        shadow.set_current_pc(0x1000);
        shadow.check_read(8, 1);

        assert_eq!(shadow.violation_count(), 1);
        let v = &shadow.violations()[0];
        assert_eq!(v.kind, ViolationKind::InvalidRead);
        assert_eq!(v.addr, 8);
        assert_eq!(v.pc, 0x1000);
        assert_eq!(v.reason, Some(PoisonReason::Redzone));
    }

    #[test]
    fn redzone_write_is_a_violation_and_still_a_write_would_proceed() {
        // check_write itself doesn't perform the underlying write (that's
        // memory.rs's job) -- this just verifies it flags the violation
        // and leaves the poisoned state alone (a write to unaddressable
        // memory doesn't heal it).
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(8, 4, PoisonReason::Freed);

        shadow.check_write(8, 1);

        assert_eq!(shadow.violation_count(), 1);
        assert_eq!(shadow.violations()[0].kind, ViolationKind::InvalidWrite);
        assert_eq!(shadow.state(8), ShadowState::Unaddressable);
    }

    #[test]
    fn four_byte_read_straddling_a_redzone_is_a_violation() {
        let mut shadow = ShadowMap::new(16);
        // Bytes 0..8 valid, 8..16 a redzone.
        shadow.mark_unaddressable(8, 8, PoisonReason::Redzone);

        // A 4-byte read at address 6 covers bytes 6,7 (valid) and 8,9
        // (redzone) -- straddling in.
        shadow.check_read(6, 4);

        // One access, one violation: `check_read` stops at the first
        // offending byte rather than logging byte 8 and byte 9
        // separately, since both describe the same access and the same
        // bug (and the per-byte addresses would defeat dedup, whose key
        // includes the address). The reported address is the first byte
        // that actually offended, not the access's base.
        assert_eq!(shadow.violation_count(), 1, "one access reports once");
        let v = &shadow.violations()[0];
        assert_eq!(v.addr, 8, "reports the first offending byte");
        assert_eq!(v.size, 4, "and remembers the whole access's size");
    }

    #[test]
    fn dedup_by_pc_addr_kind_counts_hits_instead_of_growing_the_log() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(4, 1, PoisonReason::Redzone);
        shadow.set_current_pc(0x2000);

        for _ in 0..5 {
            shadow.check_read(4, 1);
        }

        assert_eq!(shadow.violations().len(), 1);
        assert_eq!(shadow.violations()[0].hits, 5);
        assert_eq!(shadow.violation_count(), 5);
    }

    #[test]
    fn different_pc_for_the_same_address_is_a_separate_violation() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(4, 1, PoisonReason::Redzone);

        shadow.set_current_pc(0x2000);
        shadow.check_read(4, 1);
        shadow.set_current_pc(0x3000);
        shadow.check_read(4, 1);

        assert_eq!(shadow.violations().len(), 2);
    }

    #[test]
    fn log_cap_suppresses_further_distinct_violations_but_keeps_counting() {
        let mut shadow = ShadowMap::new(MAX_VIOLATIONS + 10);
        for i in 0..(MAX_VIOLATIONS + 10) as u32 {
            shadow.mark_unaddressable(i, 1, PoisonReason::Redzone);
        }

        for i in 0..(MAX_VIOLATIONS + 10) as u32 {
            shadow.set_current_pc(i); // distinct pc -> distinct violation each time
            shadow.check_read(i, 1);
        }

        assert_eq!(shadow.violations().len(), MAX_VIOLATIONS);
        assert_eq!(shadow.suppressed_count(), 10);
    }

    #[test]
    fn write_to_uninit_marks_it_valid() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_uninit(0, 4);
        assert_eq!(shadow.state(0), ShadowState::Uninit);

        shadow.check_write(0, 4);

        assert_eq!(shadow.state(0), ShadowState::Valid);
        assert_eq!(shadow.state(3), ShadowState::Valid);
        // Writing to Uninit is not itself a violation.
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn uninit_read_is_silent_by_default_but_reported_when_enabled() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_uninit(0, 4);

        shadow.check_read(0, 1);
        assert_eq!(shadow.violation_count(), 0, "off by default");

        shadow.report_uninit = true;
        shadow.check_read(0, 1);
        assert_eq!(shadow.violation_count(), 1);
        assert_eq!(shadow.violations()[0].kind, ViolationKind::UninitRead);
    }

    #[test]
    fn clr_dummy_read_pending_suppresses_uninit_read_but_not_unaddressable() {
        // Issue #222: while the exemption is set, an Uninit read is
        // silent even with report_uninit on...
        let mut shadow = ShadowMap::new(16);
        shadow.report_uninit = true;
        shadow.mark_uninit(0, 4);
        shadow.set_clr_dummy_read_pending(true);
        shadow.check_read(0, 4);
        assert_eq!(
            shadow.violation_count(),
            0,
            "a CLR dummy read of Uninit memory must not report"
        );

        // ...but a genuinely unaddressable destination still reports --
        // the exemption is specifically for Uninit, not Unaddressable.
        shadow.mark_unaddressable(8, 4, PoisonReason::Freed);
        shadow.check_read(8, 4);
        assert_eq!(
            shadow.violation_count(),
            1,
            "CLR through a bad pointer is a real bug, not excused"
        );

        // Clearing the exemption (as the run loop does after every
        // instruction) restores normal Uninit reporting.
        shadow.set_clr_dummy_read_pending(false);
        shadow.check_read(0, 4);
        assert_eq!(shadow.violation_count(), 2);
    }

    #[test]
    fn copy_range_propagates_uninit_without_reporting_or_healing() {
        // Issue #232's core ask: a copy of an Uninit source must leave
        // the destination Uninit too, not heal it to Valid the way an
        // ordinary checked write would, and must not report anything
        // even with report_uninit on.
        let mut shadow = ShadowMap::new(32);
        shadow.report_uninit = true;
        shadow.mark_uninit(0, 4);

        shadow.copy_range(0, 16, 4);

        assert_eq!(
            shadow.violation_count(),
            0,
            "copying Uninit bytes must not report a read"
        );
        assert_eq!(
            shadow.state(16),
            ShadowState::Uninit,
            "the destination must inherit Uninit, not be healed to Valid"
        );
    }

    #[test]
    fn copy_range_propagates_valid_bytes_normally() {
        let mut shadow = ShadowMap::new(32);
        // Bytes start Valid by default (see ShadowMap::new's doc).
        shadow.copy_range(0, 16, 4);
        assert_eq!(shadow.violation_count(), 0);
        assert_eq!(shadow.state(16), ShadowState::Valid);
    }

    #[test]
    fn copy_range_still_reports_an_unaddressable_source_and_heals_the_destination() {
        // The exemption above is specifically for Uninit, not
        // Unaddressable: copying from a bad pointer (e.g. a
        // use-after-free) is a real bug it must not hide. The
        // destination still ends up Valid, same as any write this
        // runtime doesn't refuse outright.
        let mut shadow = ShadowMap::new(32);
        shadow.mark_unaddressable(0, 4, PoisonReason::Freed);
        // The destination starts Uninit to prove copy_range doesn't
        // just leave it untouched on the Unaddressable path.
        shadow.mark_uninit(16, 4);

        shadow.copy_range(0, 16, 4);

        assert_eq!(
            shadow.violation_count(),
            1,
            "copying from a freed source must still be reported"
        );
        assert_eq!(shadow.violations()[0].kind, ViolationKind::InvalidRead);
        assert_eq!(shadow.violations()[0].reason, Some(PoisonReason::Freed));
        assert_eq!(
            shadow.state(16),
            ShadowState::Valid,
            "the destination still ends up Valid, same as any other write"
        );
    }

    /// Issue #655: a `CopyMem` whose destination runs into a redzone or a freed
    /// block is an overflow the sanitizer exists to catch. It reports one
    /// `InvalidWrite` per run of bad bytes and leaves them poisoned.
    #[test]
    fn copy_range_reports_a_destination_in_a_redzone_and_keeps_the_poison() {
        let mut shadow = ShadowMap::new(64);
        shadow.mark_valid(0, 8);
        shadow.mark_valid(16, 4);
        shadow.mark_unaddressable(20, 8, PoisonReason::Redzone);

        // 8 bytes into a 4-byte block followed by its redzone.
        shadow.copy_range(0, 16, 8);

        assert_eq!(shadow.violation_count(), 1);
        let violation = &shadow.violations()[0];
        assert_eq!(violation.kind, ViolationKind::InvalidWrite);
        assert_eq!(violation.addr, 20);
        assert_eq!(violation.reason, Some(PoisonReason::Redzone));
        assert_eq!(
            shadow.state(19),
            ShadowState::Valid,
            "the block's own bytes"
        );
        for addr in 20..24 {
            assert_eq!(
                shadow.state(addr),
                ShadowState::Unaddressable,
                "the redzone stays poisoned at {addr}"
            );
        }
    }

    #[test]
    fn copy_range_into_a_freed_block_reports_once_per_run() {
        let mut shadow = ShadowMap::new(64);
        shadow.mark_valid(0, 8);
        shadow.mark_unaddressable(16, 8, PoisonReason::Freed);

        shadow.copy_range(0, 16, 8);

        assert_eq!(shadow.violation_count(), 1, "one run, one report");
        assert_eq!(shadow.violations()[0].kind, ViolationKind::InvalidWrite);
        assert_eq!(shadow.violations()[0].reason, Some(PoisonReason::Freed));
        assert_eq!(shadow.state(16), ShadowState::Unaddressable);
    }

    /// Overlapping ranges: the destination takes the source's states as they were
    /// before the copy, not as the copy has already changed them.
    #[test]
    fn copy_range_with_overlapping_ranges_uses_the_sources_original_states() {
        let mut shadow = ShadowMap::new(32);
        shadow.mark_valid(0, 2);
        shadow.mark_uninit(2, 2);

        // dest = src + 2, forward-overlapping: [V V U U] -> bytes 2..6.
        shadow.copy_range(0, 2, 4);

        let states: Vec<_> = (0..6).map(|a| shadow.state(a)).collect();
        use ShadowState::{Uninit as U, Valid as V};
        assert_eq!(states, [V, V, V, V, U, U]);
    }

    #[test]
    fn copy_range_reports_once_per_contiguous_unaddressable_run_not_once_per_byte() {
        // A 4-byte Unaddressable run must report once, not four times
        // (one per byte) -- `(pc, addr, kind)` dedup alone doesn't
        // collapse this the way it does for check_read's bounded
        // 1/2/4-byte accesses, since every byte here has a different
        // addr. But two SEPARATE bad runs within one copy are two
        // separate incidents and must both report.
        let mut shadow = ShadowMap::new(64);
        shadow.mark_unaddressable(0, 4, PoisonReason::Freed); // run 1
        shadow.mark_valid(4, 4); // a gap back to normal memory
        shadow.mark_unaddressable(8, 4, PoisonReason::Redzone); // run 2

        shadow.copy_range(0, 32, 12);

        assert_eq!(
            shadow.violation_count(),
            2,
            "one report per contiguous bad run, not one per byte and not \
             capped at one for the whole copy"
        );
        let kinds_and_reasons: Vec<_> = shadow
            .violations()
            .iter()
            .map(|v| (v.kind, v.reason))
            .collect();
        assert!(
            kinds_and_reasons.contains(&(ViolationKind::InvalidRead, Some(PoisonReason::Freed)))
        );
        assert!(
            kinds_and_reasons.contains(&(ViolationKind::InvalidRead, Some(PoisonReason::Redzone)))
        );
    }

    #[test]
    fn mark_valid_clears_a_previous_poison_reason() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(0, 4, PoisonReason::Freed);
        shadow.mark_valid(0, 4);

        shadow.check_read(0, 1);

        assert_eq!(shadow.violation_count(), 0);
        assert_eq!(shadow.state(0), ShadowState::Valid);
    }

    #[test]
    fn mark_ranges_clamp_to_the_map_length_without_panicking() {
        let mut shadow = ShadowMap::new(8);
        shadow.mark_unaddressable(4, 100, PoisonReason::Redzone);
        assert_eq!(shadow.state(4), ShadowState::Unaddressable);
        assert_eq!(shadow.state(7), ShadowState::Unaddressable);

        // Entirely out of range: no panic, no effect.
        shadow.mark_unaddressable(1000, 4, PoisonReason::Redzone);
        shadow.mark_uninit(1000, 4);
        shadow.mark_valid(1000, 4);

        // addr overflowing u32 when added to len: no panic.
        shadow.mark_unaddressable(u32::MAX - 2, 10, PoisonReason::Redzone);
    }

    #[test]
    fn poison_reason_round_trips_every_variant() {
        for reason in PoisonReason::ALL {
            let mut shadow = ShadowMap::new(16);
            shadow.mark_unaddressable(4, 1, reason);
            assert_eq!(shadow.state(4), ShadowState::Unaddressable);
            assert_eq!(shadow.poison_reason(4), Some(reason));
        }
    }

    #[test]
    fn poison_reason_is_none_for_valid_uninit_and_out_of_range() {
        let mut shadow = ShadowMap::new(16);
        assert_eq!(shadow.poison_reason(0), None, "default Valid");

        shadow.mark_uninit(0, 4);
        assert_eq!(shadow.poison_reason(0), None, "Uninit has no reason");

        assert_eq!(shadow.poison_reason(1000), None, "out of range");
    }

    #[test]
    fn mark_valid_and_mark_uninit_clear_a_previously_set_reason() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(0, 4, PoisonReason::Freed);
        assert_eq!(shadow.poison_reason(0), Some(PoisonReason::Freed));

        shadow.mark_valid(0, 4);
        assert_eq!(
            shadow.poison_reason(0),
            None,
            "mark_valid must clear the old reason, not leave it stale \
             behind a Valid state"
        );

        shadow.mark_unaddressable(0, 4, PoisonReason::Redzone);
        assert_eq!(shadow.poison_reason(0), Some(PoisonReason::Redzone));

        shadow.mark_uninit(0, 4);
        assert_eq!(
            shadow.poison_reason(0),
            None,
            "mark_uninit must clear the old reason, not leave it stale \
             behind an Uninit state"
        );
    }

    #[test]
    fn a_large_poisoned_range_is_marked_and_queried_without_issue() {
        // This is the case that motivated collapsing `states` +
        // `reasons: HashMap<u32, PoisonReason>` into one Vec<u8>: a
        // below-stack-pointer guard region can be megabytes, and a
        // per-byte HashMap entry for each one would be a scalability
        // landmine.
        const ONE_MIB: u32 = 1024 * 1024;
        let mut shadow = ShadowMap::new((4 * ONE_MIB) as usize);

        shadow.mark_unaddressable(ONE_MIB, ONE_MIB, PoisonReason::BelowStackPointer);

        assert_eq!(shadow.state(ONE_MIB - 1), ShadowState::Valid);
        assert_eq!(shadow.state(ONE_MIB), ShadowState::Unaddressable);
        assert_eq!(
            shadow.poison_reason(ONE_MIB),
            Some(PoisonReason::BelowStackPointer)
        );
        assert_eq!(
            shadow.state(ONE_MIB + ONE_MIB / 2),
            ShadowState::Unaddressable
        );
        assert_eq!(shadow.state(2 * ONE_MIB - 1), ShadowState::Unaddressable);
        assert_eq!(shadow.state(2 * ONE_MIB), ShadowState::Valid);

        shadow.set_current_pc(0x4000);
        shadow.check_read(ONE_MIB + 42, 1);
        assert_eq!(shadow.violation_count(), 1);
        assert_eq!(
            shadow.violations()[0].reason,
            Some(PoisonReason::BelowStackPointer)
        );
    }

    #[test]
    fn report_renders_pc_kind_size_address_and_reason() {
        let mut shadow = ShadowMap::new(0x20);
        shadow.mark_unaddressable(0x10, 2, PoisonReason::Redzone);
        shadow.set_current_pc(0x3a1c);
        shadow.check_read(0x10, 2);

        let report = shadow.report();
        assert!(report.contains("invalid 2-byte read"));
        assert!(report.contains("0x00000010"));
        assert!(report.contains("heap redzone"));
        assert!(report.contains("0x00003a1c"));
    }

    // -- Stack-pointer tracking -------------------------------------

    #[test]
    fn grace_band_forgiven_write_heals_the_byte() {
        // Issue #68: a below-SP write inside the grace band is forgiven
        // (no violation), but it must not stay poisoned -- it's the
        // push itself, a real write, so the byte should read back as
        // Valid. Before this fix it stayed Unaddressable, which
        // (indirectly, via the later state changing to Uninit as SP
        // tracking caught up) made the value a JSR/push just wrote look
        // never-written to a later read.
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);
        // 4 bytes just below the current SP -- squarely inside
        // BELOW_SP_GRACE_BYTES, exactly like the store half of
        // `move.l d0,-(sp)` before the run loop republishes the new SP.
        assert_eq!(shadow.state(0x17fc), ShadowState::Unaddressable);

        shadow.check_write(0x17fc, 4);

        assert_eq!(
            shadow.state(0x17fc),
            ShadowState::Valid,
            "a forgiven below-SP write must heal the byte, not leave it poisoned"
        );
        assert_eq!(shadow.state(0x17ff), ShadowState::Valid);
        assert_eq!(shadow.violation_count(), 0, "still forgiven, not reported");

        // A subsequent read of that same byte must not be flagged
        // either -- it's a real, valid value now.
        shadow.check_read(0x17fc, 4);
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn grace_band_covers_fmovem_x_of_six_fpu_registers() {
        // Issue #180: `fmovem.x fp2-fp7,-(sp)` (gcc's FP-register-save
        // prologue) pushes 6 registers * 12 bytes (96-bit extended
        // precision) = 72 bytes before the run loop republishes the new
        // SP -- deeper than movem.l's 64-byte widest push, so the old
        // grace band flagged the deepest 8 bytes of the store as
        // below-SP violations even though the whole write is one
        // instruction's predecrement push.
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);

        shadow.check_write(0x1800 - 72, 72);

        assert_eq!(
            shadow.violation_count(),
            0,
            "a 72-byte fmovem.x push must be forgiven, not flagged below-SP"
        );
    }

    #[test]
    fn begin_stack_tracking_poisons_below_the_initial_sp() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);

        assert_eq!(shadow.state(0x0fff), ShadowState::Valid, "outside stack");
        assert_eq!(shadow.state(0x1000), ShadowState::Unaddressable);
        assert_eq!(
            shadow.poison_reason(0x1000),
            Some(PoisonReason::BelowStackPointer)
        );
        assert_eq!(shadow.state(0x17ff), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x1800), ShadowState::Valid, "at/above sp");
        assert_eq!(shadow.state(0x1fff), ShadowState::Valid);
    }

    #[test]
    fn stack_growth_marks_the_new_bytes_uninit_not_valid() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);

        // sp decreases: the stack grew by pushing 0x100 bytes.
        shadow.update_stack_pointer(0x1700);

        assert_eq!(
            shadow.state(0x1700),
            ShadowState::Uninit,
            "newly-used stack is Uninit, not Valid -- see module doc"
        );
        assert_eq!(shadow.state(0x17ff), ShadowState::Uninit);
        // Below the new sp is still poisoned.
        assert_eq!(shadow.state(0x1000), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x16ff), ShadowState::Unaddressable);
        // Reading Uninit isn't reported unless report_uninit is set.
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn stack_growth_leaves_an_already_written_byte_valid() {
        // Issue #68: on m68k a push writes as it decrements, so by the
        // time update_stack_pointer observes growth, check_write_byte
        // has typically already promoted the byte(s) right at the new
        // SP to Valid. A blanket mark_uninit over the whole delta would
        // clobber that back to Uninit and make the pushed value read
        // back as never-written; promote_unaddressable_to_uninit must
        // leave an already-Valid byte alone.
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);

        // Simulate what a `move.l d0,-(sp)` at 0x17fc does: the write
        // path already healed the 4 bytes it wrote to Valid, before the
        // run loop tells update_stack_pointer the SP moved.
        shadow.check_write(0x17fc, 4);
        assert_eq!(shadow.state(0x17fc), ShadowState::Valid);

        // The run loop now republishes the new SP. The delta is
        // [0x17fc, 0x1800) -- exactly the 4 bytes just written, plus
        // nothing else in this case.
        shadow.update_stack_pointer(0x17fc);

        assert_eq!(
            shadow.state(0x17fc),
            ShadowState::Valid,
            "a byte the push instruction already wrote must not be \
             clobbered back to Uninit"
        );

        // A byte in the delta that was never actually written by this
        // instruction (e.g. a `sub.l #8,sp` frame reservation with no
        // store) is still genuinely newly-exposed stack, and must still
        // be promoted to Uninit so a later uninitialized read of it is
        // caught.
        shadow.update_stack_pointer(0x17f4); // reserve 8 more bytes, nothing written
        assert_eq!(
            shadow.state(0x17f4),
            ShadowState::Uninit,
            "a byte that was never written is still newly-exposed stack"
        );
        assert_eq!(shadow.state(0x17fb), ShadowState::Uninit);
        // The earlier, already-written bytes are still untouched.
        assert_eq!(shadow.state(0x17fc), ShadowState::Valid);
    }

    #[test]
    fn stack_shrink_marks_the_released_bytes_below_stack_pointer() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1700);

        // sp increases: the stack shrank, releasing [0x1700, 0x1900).
        shadow.update_stack_pointer(0x1900);

        assert_eq!(shadow.state(0x1700), ShadowState::Unaddressable);
        assert_eq!(
            shadow.poison_reason(0x1700),
            Some(PoisonReason::BelowStackPointer)
        );
        assert_eq!(shadow.state(0x18ff), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x1900), ShadowState::Valid, "still in use");

        shadow.set_current_pc(0x99);
        shadow.check_read(0x1800, 1);
        assert_eq!(shadow.violation_count(), 1);
        assert_eq!(
            shadow.violations()[0].reason,
            Some(PoisonReason::BelowStackPointer)
        );
    }

    #[test]
    fn unchanged_stack_pointer_does_nothing() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);
        let before = shadow.snapshot();

        shadow.update_stack_pointer(0x1800);
        shadow.update_stack_pointer(0x1800);
        shadow.update_stack_pointer(0x1800);

        assert_eq!(
            shadow.snapshot(),
            before,
            "no shadow byte should have moved"
        );
    }

    #[test]
    fn sp_leaving_the_tracked_region_clears_stale_poison_and_call_frames() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);
        assert_eq!(shadow.state(0x1000), ShadowState::Unaddressable);
        // A call frame recorded on the stack we're about to abandon.
        shadow.record_call(0x17fc, 0x1234);

        // StackSwap (or supervisor mode) hands the CPU a completely
        // different stack, far outside [0x1000, 0x2000).
        shadow.update_stack_pointer(0x8000);

        // The abandoned region's stale BelowStackPointer poison must be
        // retracted -- left in place, it would become a landmine for
        // whatever later reuses those guest addresses (the real
        // false-positive class this fixes; see this module's doc).
        assert_eq!(shadow.state(0x1000), ShadowState::Valid);
        assert_eq!(shadow.state(0x17ff), ShadowState::Valid);
        shadow.check_read(0x1000, 4);
        shadow.check_write(0x17ff, 1);
        assert_eq!(shadow.violation_count(), 0);

        // The abandoned call frame must not be checked either.
        shadow.check_return(0x17fc, 0x1234);
        assert_eq!(shadow.violation_count(), 0);

        // While suspended, further moves (even ones that look like a
        // huge "delta" against the old sp) must still be no-ops.
        let after_leaving = shadow.snapshot();
        shadow.update_stack_pointer(0x8100);
        shadow.update_stack_pointer(0x7000);
        assert_eq!(shadow.snapshot(), after_leaving);
    }

    #[test]
    fn sp_re_entering_the_tracked_region_resumes_and_re_poisons_from_the_new_baseline() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);

        shadow.update_stack_pointer(0x8000); // leave (e.g. supervisor mode)
        shadow.update_stack_pointer(0x1750); // return to the original stack

        // Detection must actually resume: the resumed baseline
        // re-poisons [base, sp) exactly as begin_stack_tracking would,
        // rather than leaving the whole region silently (and therefore
        // undetectably) Valid for the rest of the run.
        assert_eq!(shadow.state(0x1000), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x174f), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x1750), ShadowState::Valid);

        // Tracking is active again: a subsequent move produces a normal
        // incremental delta relative to the resumed baseline (0x1750),
        // not relative to whatever sp was before we left (0x1800).
        shadow.update_stack_pointer(0x1740);
        assert_eq!(shadow.state(0x1740), ShadowState::Uninit);
        assert_eq!(shadow.state(0x174f), ShadowState::Uninit);
    }

    #[test]
    fn absurd_delta_is_clamped_to_the_tracked_region_not_the_whole_map() {
        let mut shadow = ShadowMap::new(0x10000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);

        // A jump far outside the tracked region must be treated as
        // "left the region" (see the leaving-tracking test), never as
        // a same-region delta that would try to poison from 0x1800 up
        // to/through u32::MAX.
        shadow.update_stack_pointer(u32::MAX);

        assert_eq!(
            shadow.state(0x1800),
            ShadowState::Valid,
            "old sp position must be untouched, not swept into a bogus poison"
        );
        assert_eq!(shadow.state(0xffff), ShadowState::Valid);

        // A legitimate huge-but-in-region delta (grow all the way to
        // stack_base from the freshly-resumed baseline) is still fine
        // and stays inside [base, top].
        shadow.update_stack_pointer(0x1900); // re-enter, new baseline
        shadow.update_stack_pointer(0x1000); // grow to the very base
        assert_eq!(shadow.state(0x1000), ShadowState::Uninit);
        assert_eq!(shadow.state(0x18ff), ShadowState::Uninit);
        // Above the resumed baseline was never part of this delta.
        assert_eq!(shadow.state(0x1900), ShadowState::Valid);
        // Never touched outside the map/region regardless.
        assert_eq!(shadow.state(0x2000), ShadowState::Valid);
    }

    #[test]
    fn reset_stack_tracking_clears_the_previous_region_stale_poison() {
        // The below-SP half of the sc/StackSwap bug: a shadow map that
        // still says an address is BelowStackPointer, purely because
        // the task that used to own that stack region swapped away
        // from it, with no other claim on the memory ever established.
        let mut shadow = ShadowMap::new(0x4000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);
        assert_eq!(shadow.state(0x1000), ShadowState::Unaddressable);

        // StackSwap onto an entirely different (e.g. heap-allocated)
        // stack region.
        shadow.reset_stack_tracking(0x3000, 0x3800, 0x3800);

        // The old region's poison must be gone -- it no longer
        // describes anything live once the task has swapped off that
        // stack.
        assert_eq!(shadow.state(0x1000), ShadowState::Valid);
        assert_eq!(shadow.state(0x17ff), ShadowState::Valid);
        shadow.check_read(0x1500, 4);
        assert_eq!(shadow.violation_count(), 0);

        // The new region is tracked and poisoned exactly as
        // begin_stack_tracking would (sp == top here, so the whole
        // region below it is poisoned).
        assert_eq!(shadow.state(0x3000), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x37ff), ShadowState::Unaddressable);
    }

    #[test]
    fn clearing_a_stack_region_leaves_the_byte_at_its_top_alone() {
        // `top` is tc_SPUpper, one past the stack: what is there belongs to
        // whatever follows (a heap block's redzone, say), and clearing the
        // stack must not erase its poison.
        let mut shadow = ShadowMap::new(0x4000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);
        shadow.mark_unaddressable(0x2000, 8, PoisonReason::Redzone);
        shadow.reset_stack_tracking(0x3000, 0x3800, 0x3800);
        assert_eq!(
            shadow.state(0x1fff),
            ShadowState::Valid,
            "the stack's last byte"
        );
        assert_eq!(
            shadow.state(0x2000),
            ShadowState::Unaddressable,
            "the byte past it keeps its redzone"
        );
    }

    #[test]
    fn reset_stack_tracking_clears_pending_call_frames() {
        // The return-address half of the sc/StackSwap bug: a frame
        // recorded on the old stack must not survive to collide with an
        // unrelated frame the new stack later records at the same
        // guest address.
        let mut shadow = ShadowMap::new(0x4000);
        shadow.begin_stack_tracking(0x1000, 0x2000, 0x1800);
        // A call recorded on the old stack, never returned through --
        // StackSwap abandons it, same as a longjmp would.
        shadow.record_call(0x17fc, 0x1234);

        // The new stack happens to reuse the exact same guest address
        // for its own, entirely unrelated frame.
        shadow.reset_stack_tracking(0x3000, 0x3800, 0x3800);
        shadow.record_call(0x17fc, 0x5678);

        // A return through 0x17fc now belongs to the new frame; it must
        // be judged against 0x5678 on its own merits, not flagged as
        // corruption against the abandoned old-stack frame's 0x1234.
        shadow.check_return(0x17fc, 0x5678);
        assert_eq!(
            shadow.violation_count(),
            0,
            "the reused slot's new frame must be judged on its own merits"
        );
    }

    // -- Shadow call stack --------------------------------------------

    #[test]
    fn clean_call_and_return_reports_nothing() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.record_call(0x1000, 0x4000);

        shadow.check_return(0x1000, 0x4000);

        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn overwritten_return_address_is_reported_with_expected_and_actual() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.record_call(0x1000, 0x4000);
        shadow.set_current_pc(0x3a1c);

        // Something smashed the stack: the slot now holds 0x41414141
        // instead of the recorded return address.
        shadow.check_return(0x1000, 0x4141_4141);

        assert_eq!(shadow.violation_count(), 1);
        let v = &shadow.violations()[0];
        assert_eq!(v.kind, ViolationKind::ReturnAddressCorrupted);
        assert_eq!(v.addr, 0x1000);
        assert_eq!(v.expected_return_addr, Some(0x4000));
        assert_eq!(v.actual_return_addr, Some(0x4141_4141));
        assert_eq!(v.pc, 0x3a1c);

        let text = v.to_string();
        assert!(text.contains("0x00004000"), "{text}");
        assert!(text.contains("0x41414141"), "{text}");
    }

    #[test]
    fn unwinding_a_frame_below_sp_reports_nothing() {
        let mut shadow = ShadowMap::new(0x2000);
        // A deep call whose frame will be abandoned by a longjmp-style
        // unwind rather than a matching RTS.
        shadow.record_call(0x0f00, 0x4000);
        // An outer call that will actually return normally.
        shadow.record_call(0x1000, 0x5000);

        // Unwind straight past the inner frame (0x0f00 < 0x1000) without
        // ever "returning" through it.
        shadow.check_return(0x1000, 0x5000);

        assert_eq!(
            shadow.violation_count(),
            0,
            "the abandoned inner frame must not be flagged"
        );
    }

    #[test]
    fn longjmp_through_a_reused_slot_reports_nothing() {
        // gcc's 20210505-1.c: main calls setjmp, then a function that
        // longjmps from two calls deeper.
        let mut shadow = ShadowMap::new(0x2000);
        // setjmp's JSR and RTS: the slot at 0x1000 held 0x4000.
        shadow.record_call(0x1000, 0x4000);
        shadow.check_return(0x1000, 0x4000);
        // The next call from main pushes its return address at the very
        // same slot, then calls twice more.
        shadow.record_call(0x1000, 0x5000);
        shadow.record_call(0x0ff8, 0x6000);
        shadow.record_call(0x0ff0, 0x7000);

        // longjmp restores setjmp's SP, writes setjmp's return address
        // into the slot and returns through it.
        shadow.check_return(0x1000, 0x4000);

        assert_eq!(
            shadow.violation_count(),
            0,
            "a longjmp landing on a reused slot must not be flagged"
        );
    }

    #[test]
    fn smashed_return_address_after_callees_returned_is_still_reported() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.record_call(0x1000, 0x5000);
        // A callee (say strcpy) that returns normally...
        shadow.record_call(0x0ff8, 0x6000);
        shadow.check_return(0x0ff8, 0x6000);

        // ...after overflowing a buffer over its caller's return address.
        shadow.check_return(0x1000, 0x4141_4141);

        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn rts_with_no_matching_frame_reports_nothing() {
        let mut shadow = ShadowMap::new(0x2000);
        // No record_call at all -- e.g. volamos's own process-startup
        // return address, which no JSR ever pushed.
        shadow.check_return(0x1000, 0x1234_5678);

        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn computed_jump_push_then_rts_idiom_reports_nothing() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.record_call(0x2000, 0x4000);

        // `move.l #target,-(sp)` followed by `rts`: a slot gets a value
        // pushed and immediately "returned" through, but record_call
        // was never told about it, so there's no frame at this slot.
        shadow.check_return(0x1ffc, 0xdead_beef);

        assert_eq!(shadow.violation_count(), 0);
        // The real recorded frame at 0x2000 is untouched by this.
        shadow.check_return(0x2000, 0x4000);
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn library_dispatch_style_pop_without_rts_does_not_get_flagged_later() {
        // volamos's own dispatch.rs pops a JSR's return address and
        // resumes there itself, without ever executing a real RTS. The
        // frame must simply become stale once sp has moved back past
        // it, not linger and misfire against some unrelated later
        // return that happens to reuse the same slot.
        let mut shadow = ShadowMap::new(0x2000);
        shadow.record_call(0x1000, 0x4000);

        // Stack pointer moves back up past 0x1000 without a check_return
        // ever happening for that frame (dispatch.rs's own doing).
        shadow.record_call(0x1004, 0x9999); // a later, unrelated call reusing/near that area

        // Reconciliation on this new call already dropped the stale
        // frame at 0x1000 (0x1000 < 0x1004), so a later return matching
        // 0x1000 again must not somehow resurrect it.
        shadow.check_return(0x1000, 0x4000);
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn call_stack_depth_is_bounded_and_drops_are_counted() {
        let mut shadow = ShadowMap::new(0x10_0000);
        // Push far more frames than MAX_CALL_STACK_DEPTH, each at a
        // strictly *decreasing* slot address -- mimicking a real
        // downward-growing stack, where each nested call's return
        // address lands below the previous one's, so record_call's own
        // "below this slot" pruning doesn't reconcile any of them away.
        let extra = 10;
        let base_slot = 0x0080_0000u32;
        for i in 0..(MAX_CALL_STACK_DEPTH + extra) as u32 {
            shadow.record_call(base_slot - i * 8, 0x9000_0000 + i);
        }

        assert_eq!(shadow.dropped_call_frames(), extra as u64);

        // The most recent (innermost) frame is still there and still
        // gets checked. Checked first, since its slot is the smallest
        // address of all recorded frames -- reconciling against it
        // can't discard any other still-live frame.
        let last = (MAX_CALL_STACK_DEPTH + extra - 1) as u32;
        let last_slot = base_slot - last * 8;
        let last_expected = 0x9000_0000 + last;
        shadow.check_return(last_slot, last_expected.wrapping_add(1));
        assert_eq!(shadow.violation_count(), 1);

        // The oldest frame (at base_slot) was dropped for exceeding the
        // depth cap, so a return matching its slot must not be found --
        // even though, being the highest address of all, reconciling
        // against it also legitimately discards every remaining frame
        // (they're all "below" it), which is why this comes last.
        shadow.check_return(base_slot, 0x9000_0000);
        assert_eq!(
            shadow.violation_count(),
            1,
            "dropped frame must not be checked against"
        );
    }

    // -- Per-PC report rollup (issue #68) ------------------------------

    #[test]
    fn report_rolls_up_a_single_pc_with_many_addresses_into_one_line() {
        // The PhxAss shape: one instruction (one PC) scanning a table,
        // touching many distinct addresses. Dedup can't collapse these
        // (the address is part of the key), so the report must.
        let mut shadow = ShadowMap::new(0x1_0000);
        shadow.mark_uninit(0x1000, 0x100);
        shadow.set_current_pc(0xe14a);
        for addr in (0x1000..0x1040).step_by(4) {
            shadow.report_uninit = true;
            shadow.check_read(addr, 4);
        }

        assert_eq!(shadow.violation_count(), 16, "16 distinct addresses hit");

        let report = shadow.report();
        assert!(
            report.contains("sanitizer: 1 site(s), 16 violation(s):"),
            "{report}"
        );
        assert!(
            report.contains(
                "PC 0x0000e14a: 16 uninitialized 4-byte reads, addresses 0x00001000-0x0000103c"
            ),
            "{report}"
        );
        // No degenerate single-line-per-address wall of text.
        assert_eq!(report.lines().count(), 2, "{report}");
    }

    #[test]
    fn report_prints_a_single_small_violation_in_full_not_collapsed() {
        // A PC with only one violation is exactly the case the rollup
        // must NOT collapse -- see report()'s doc on why a summary line
        // ("1 invalid write, address 0x...") is strictly less useful
        // than the plain per-violation line this module always printed.
        let mut shadow = ShadowMap::new(0x20);
        shadow.mark_unaddressable(0x10, 1, PoisonReason::Redzone);
        shadow.set_current_pc(0x3996);
        shadow.check_write(0x10, 1);

        let report = shadow.report();
        // The exact pre-rollup Violation::Display line, unmodified.
        assert!(
            report.contains("invalid 1-byte write at 0x00000010 (heap redzone) from PC 0x00003996"),
            "{report}"
        );
        // Not summarized into an aggregate "N ... address ..." line.
        assert!(
            !report.contains("PC 0x00003996: 1 invalid"),
            "a lone violation must not be collapsed into a summary line: {report}"
        );
    }

    #[test]
    fn report_prints_each_kind_individually_when_a_pc_has_few_violations() {
        // One PC producing two different kinds of finding (unusual, but
        // must still be handled -- see report's own doc). Both clusters
        // are below the collapse threshold, so both print in full.
        let mut shadow = ShadowMap::new(0x100);
        shadow.mark_unaddressable(0x10, 1, PoisonReason::Redzone);
        shadow.mark_uninit(0x20, 1);
        shadow.report_uninit = true;
        shadow.set_current_pc(0x4000);

        shadow.check_read(0x10, 1);
        shadow.check_read(0x20, 1);

        assert_eq!(shadow.violation_count(), 2);
        let report = shadow.report();
        assert!(
            report.contains("sanitizer: 1 site(s), 2 violation(s):"),
            "{report}"
        );
        assert!(
            report.contains("invalid 1-byte read at 0x00000010 (heap redzone) from PC 0x00004000"),
            "{report}"
        );
        assert!(
            report.contains("uninitialized 1-byte read at 0x00000020 from PC 0x00004000"),
            "{report}"
        );
    }

    #[test]
    fn report_collapses_a_cluster_only_once_it_exceeds_the_threshold() {
        // Exactly ROLLUP_COLLAPSE_THRESHOLD distinct violations of the
        // same (kind, size, reason) at one PC: still small enough to
        // print in full.
        let mut shadow = ShadowMap::new(0x100);
        shadow.mark_unaddressable(
            0x10,
            ROLLUP_COLLAPSE_THRESHOLD as u32,
            PoisonReason::Redzone,
        );
        shadow.set_current_pc(0x5000);
        for i in 0..ROLLUP_COLLAPSE_THRESHOLD as u32 {
            shadow.check_read(0x10 + i, 1);
        }
        let report = shadow.report();
        assert_eq!(
            report.matches("invalid 1-byte read").count(),
            ROLLUP_COLLAPSE_THRESHOLD,
            "at the threshold, every entry still prints individually: {report}"
        );
        assert!(!report.contains("PC 0x00005000: "), "{report}");

        // One more distinct violation of the same cluster tips it over
        // the threshold and it collapses to a single summary line.
        let mut shadow = ShadowMap::new(0x100);
        shadow.mark_unaddressable(
            0x10,
            ROLLUP_COLLAPSE_THRESHOLD as u32 + 1,
            PoisonReason::Redzone,
        );
        shadow.set_current_pc(0x5000);
        for i in 0..(ROLLUP_COLLAPSE_THRESHOLD as u32 + 1) {
            shadow.check_read(0x10 + i, 1);
        }
        let report = shadow.report();
        assert!(
            report.contains(&format!(
                "PC 0x00005000: {} invalid 1-byte reads (heap redzone), addresses 0x00000010-0x00000013",
                ROLLUP_COLLAPSE_THRESHOLD + 1
            )),
            "{report}"
        );
    }

    #[test]
    fn report_never_collapses_return_address_corruption_regardless_of_count() {
        // The whole point of a ReturnAddressCorrupted report is the
        // expected/actual pair; collapsing it into a count-and-range
        // summary would throw away the only information that matters.
        // This must hold even when there are more entries than the
        // collapse threshold would otherwise allow.
        let mut shadow = ShadowMap::new(0x10_000);
        shadow.set_current_pc(0x6000);
        let entries = ROLLUP_COLLAPSE_THRESHOLD + 3;
        for i in 0..entries as u32 {
            let slot = 0x1000 + i * 4;
            shadow.record_call(slot, 0x2000 + i);
            shadow.check_return(slot, 0x9999_0000 + i);
        }

        assert_eq!(shadow.violation_count(), entries as u64);
        let report = shadow.report();
        assert!(
            !report.contains("PC 0x00006000: "),
            "must never summarize a ReturnAddressCorrupted cluster: {report}"
        );
        for i in 0..entries as u32 {
            assert!(
                report.contains(&format!("expected {:#010x}", 0x2000 + i)),
                "{report}"
            );
            assert!(
                report.contains(&format!("found {:#010x}", 0x9999_0000 + i)),
                "{report}"
            );
        }
    }

    #[test]
    fn report_preserves_the_suppressed_count_line() {
        let mut shadow = ShadowMap::new(MAX_VIOLATIONS + 10);
        for i in 0..(MAX_VIOLATIONS + 10) as u32 {
            shadow.mark_unaddressable(i, 1, PoisonReason::Redzone);
        }
        for i in 0..(MAX_VIOLATIONS + 10) as u32 {
            shadow.set_current_pc(i);
            shadow.check_read(i, 1);
        }

        let report = shadow.report();
        assert!(
            report.contains(&format!(
                "... and 10 further violation(s) suppressed (log cap {MAX_VIOLATIONS})"
            )),
            "{report}"
        );
    }

    #[test]
    fn violations_and_violation_count_semantics_are_unchanged_by_rollup() {
        // report()'s presentation changed; the underlying accessors used
        // by callers/other tests must not have.
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(4, 1, PoisonReason::Redzone);
        shadow.set_current_pc(0x10);
        shadow.check_read(4, 1);
        shadow.set_current_pc(0x20);
        shadow.check_read(4, 1);
        shadow.check_read(4, 1);

        assert_eq!(
            shadow.violations().len(),
            2,
            "still deduped by (pc,addr,kind)"
        );
        assert_eq!(shadow.violation_count(), 3, "still sums hits");
    }

    // -- ignore_pc (issue #68) ------------------------------------------

    #[test]
    fn forget_violations_in_drops_those_from_a_pc_range_only() {
        let mut shadow = ShadowMap::new(0x1000);
        for (pc, addr) in [(0x100, 0x20), (0x104, 0x24), (0x200, 0x28), (0x104, 0x24)] {
            shadow.set_current_pc(pc);
            shadow.record(addr, 4, ViolationKind::InvalidWrite, None);
        }
        // Two distinct sites in [0x100, 0x108), one of them hit twice.
        assert_eq!(shadow.violation_count(), 4);
        assert_eq!(shadow.forget_violations_in(&[(0x100, 0x108)]), 3);
        let left = shadow.violations();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].pc, 0x200);
        // The end of a range is exclusive.
        assert_eq!(shadow.forget_violations_in(&[(0x1F0, 0x200)]), 0);

        // The log moved, and its index with it: a repeat of the surviving
        // site bumps *that* entry, and a repeat of a dropped site is
        // recorded afresh instead of landing on whatever took its slot.
        shadow.set_current_pc(0x200);
        shadow.record(0x28, 4, ViolationKind::InvalidWrite, None);
        shadow.set_current_pc(0x100);
        shadow.record(0x20, 4, ViolationKind::InvalidWrite, None);
        let now = shadow.violations();
        assert_eq!(now.len(), 2);
        assert_eq!((now[0].pc, now[0].hits), (0x200, 2));
        assert_eq!((now[1].pc, now[1].hits), (0x100, 1));
    }

    #[test]
    fn ignore_pc_suppresses_future_violations_at_that_pc() {
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(4, 1, PoisonReason::Redzone);
        shadow.ignore_pc(0x1000);

        shadow.set_current_pc(0x1000);
        shadow.check_read(4, 1);
        assert_eq!(shadow.violation_count(), 0, "ignored PC produces nothing");

        // A different, non-ignored PC touching the same address is
        // still reported -- ignoring is per-PC, not per-address.
        shadow.set_current_pc(0x2000);
        shadow.check_read(4, 1);
        assert_eq!(shadow.violation_count(), 1);
        assert_eq!(shadow.violations()[0].pc, 0x2000);
    }

    #[test]
    fn ignore_pc_also_suppresses_return_address_corruption() {
        let mut shadow = ShadowMap::new(0x2000);
        shadow.ignore_pc(0x3a1c);
        shadow.record_call(0x1000, 0x4000);
        shadow.set_current_pc(0x3a1c);

        shadow.check_return(0x1000, 0x4141_4141);

        assert_eq!(shadow.violation_count(), 0);
    }
    // --- multi-segment shadow (issue #332) ---

    fn two_segment_shadow() -> ShadowMap {
        // RAM at 0x1000..0x2000 and 0x8000_0000..0x8000_1000, nothing between.
        ShadowMap::with_ranges(&[(0x1000, 0x2000), (0x8000_0000, 0x8000_1000)])
    }

    #[test]
    fn ranges_in_different_segments_are_marked_independently() {
        let mut shadow = two_segment_shadow();
        assert_eq!(shadow.len(), 0x1000 + 0x1000);
        shadow.mark_unaddressable(0x1FF0, 16, PoisonReason::Redzone);
        shadow.mark_uninit(0x8000_0010, 4);
        assert_eq!(shadow.state(0x1FF0), ShadowState::Unaddressable);
        assert_eq!(shadow.state(0x1FEF), ShadowState::Valid);
        assert_eq!(shadow.state(0x8000_0010), ShadowState::Uninit);
        assert_eq!(shadow.poison_reason(0x1FFF), Some(PoisonReason::Redzone));
        assert_eq!(shadow.poison_reason(0x8000_0010), None);
        // The gap and everything outside is unshadowed: valid, no panic.
        for addr in [0, 0x0FFF, 0x2000, 0x7FFF_FFFF, 0x8000_1000, u32::MAX] {
            assert_eq!(shadow.state(addr), ShadowState::Valid, "{addr:#X}");
        }
    }

    #[test]
    fn a_range_spanning_a_gap_touches_only_the_shadowed_bytes() {
        let mut shadow = two_segment_shadow();
        // From the last 8 bytes of the first segment across 2 GiB of
        // nothing into the first 8 bytes of the second.
        shadow.mark_unaddressable(0x1FF8, 0x8000_0010 - 0x1FF8, PoisonReason::Freed);
        assert_eq!(shadow.state(0x1FF7), ShadowState::Valid);
        for addr in (0x1FF8..0x2000).chain(0x8000_0000..0x8000_0010) {
            assert_eq!(shadow.state(addr), ShadowState::Unaddressable, "{addr:#X}");
        }
        assert_eq!(shadow.state(0x8000_0010), ShadowState::Valid);
        // A range running off the top of the address space is clamped.
        shadow.mark_uninit(0x8000_0FF0, u32::MAX);
        assert_eq!(shadow.state(0x8000_0FFF), ShadowState::Uninit);
        // And a zero-length one is a no-op.
        shadow.mark_valid(0x1000, 0);
    }

    #[test]
    fn violations_in_a_later_segment_are_reported_with_their_address() {
        let mut shadow = two_segment_shadow();
        shadow.mark_unaddressable(0x8000_0100, 8, PoisonReason::Freed);
        shadow.check_read(0x8000_0104, 4);
        let v = shadow.violations();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].kind, ViolationKind::InvalidRead);
        assert_eq!(v[0].addr, 0x8000_0104);
    }

    // --- guest low-memory / wild-pointer checks (issues #71, #72) ---

    /// A shadow map over `0..0x1000` and `0x2000..0x3000`, both detectors
    /// on, with a PC published so reports are attributable.
    fn access_shadow() -> ShadowMap {
        let mut shadow = ShadowMap::with_ranges(&[(0, 0x1000), (0x2000, 0x3000)]);
        shadow.report_low_memory = true;
        shadow.report_wild = true;
        shadow.set_current_pc(0x500);
        shadow
    }

    #[test]
    fn a_violation_belongs_to_the_detector_that_found_it() {
        let shadow = access_shadow();
        shadow.check_guest_access(0, 2, true); // NULL pointer
        shadow.check_guest_access(0x101, 1, true); // vector table
        shadow.check_guest_access(0xAAAA_4444, 4, false); // nowhere
        shadow.check_guest_access(0x0000_8000, 4, false); // just past RAM
        let classes: Vec<ViolationClass> =
            shadow.violations().iter().map(Violation::class).collect();
        assert_eq!(
            classes,
            [
                ViolationClass::LowMemory,
                ViolationClass::LowMemory,
                ViolationClass::Wild,
                ViolationClass::Wild
            ]
        );

        // A heap access to poisoned memory, an uninitialized read and a
        // corrupted return address are none of those two.
        let mut heap = ShadowMap::new(0x2000);
        heap.report_uninit = true;
        heap.mark_unaddressable(0x1000, 4, PoisonReason::Redzone);
        heap.check_read(0x1000, 4);
        heap.mark_uninit(0x1100, 4);
        heap.check_read(0x1100, 4);
        let classes: Vec<ViolationClass> = heap.violations().iter().map(Violation::class).collect();
        assert_eq!(classes, [ViolationClass::Heap, ViolationClass::Uninit]);
    }

    #[test]
    fn the_machine_readable_names_are_stable_and_distinct() {
        let classes: Vec<&str> = ViolationClass::ALL.iter().map(|c| c.name()).collect();
        assert_eq!(
            classes,
            ["heap", "uninit", "return_address", "low_memory", "wild"]
        );
        let sites = [
            AccessSite::NullPointer,
            AccessSite::VectorTable,
            AccessSite::HardwareRegisters,
            AccessSite::KickstartRom,
            AccessSite::ZorroAutoconfig,
            AccessSite::PastEndOfRam,
            AccessSite::Unmapped,
        ];
        let names: std::collections::BTreeSet<&str> = sites.iter().map(|s| s.name()).collect();
        assert_eq!(names.len(), sites.len(), "every site has its own name");
        assert_eq!(AccessSite::NullPointer.name(), "null_pointer");
        assert_eq!(
            PoisonReason::BelowStackPointer.name(),
            "below_stack_pointer"
        );
    }

    #[test]
    fn a_debugger_is_given_the_first_violation_of_each_site_only() {
        let mut shadow = access_shadow();
        shadow.set_stop_on_new_site(true);

        shadow.check_guest_access(8, 2, false);
        let first = shadow.take_new_site().expect("a new site");
        assert_eq!((first.pc, first.addr), (0x500, 8));
        assert!(!shadow.has_new_site(), "taken");

        // The same instruction again, and at another address: the site
        // already stopped.
        shadow.check_guest_access(8, 2, false);
        shadow.check_guest_access(10, 2, false);
        assert_eq!(shadow.take_new_site(), None);

        shadow.set_current_pc(0x504);
        shadow.check_guest_access(10, 2, false);
        assert_eq!(shadow.take_new_site().map(|v| v.pc), Some(0x504));
        assert_eq!(shadow.violation_count(), 4, "all are still reported");
    }

    #[test]
    fn new_sites_pending_together_are_taken_in_order() {
        let mut shadow = access_shadow();
        shadow.set_stop_on_new_site(true);
        shadow.check_guest_access(8, 2, false);
        shadow.set_current_pc(0x504);
        shadow.check_guest_access(8, 2, false);

        let flag = shadow.new_site_flag();
        assert_eq!(shadow.take_new_site().map(|v| v.pc), Some(0x500));
        assert!(flag.load(Ordering::Relaxed), "one is still pending");
        assert_eq!(shadow.take_new_site().map(|v| v.pc), Some(0x504));
        assert!(!flag.load(Ordering::Relaxed));
    }

    #[test]
    fn dropping_a_library_calls_sites_keeps_those_pending_before_it() {
        let mut shadow = access_shadow();
        shadow.set_stop_on_new_site(true);
        shadow.check_guest_access(8, 2, false);
        let before_the_call = shadow.new_sites_len();

        // The call's own access, at its vector's PC.
        shadow.set_current_pc(0x600);
        shadow.check_guest_access(12, 2, false);
        shadow.truncate_new_sites(before_the_call);

        let flag = shadow.new_site_flag();
        assert!(flag.load(Ordering::Relaxed), "the instruction's is pending");
        assert_eq!(shadow.take_new_site().map(|v| v.pc), Some(0x500));
        assert_eq!(shadow.take_new_site(), None, "the call's is dropped");
        assert_eq!(shadow.violation_count(), 2, "both are reported");
    }

    #[test]
    fn a_new_site_after_the_log_is_full_still_stops() {
        let mut shadow = access_shadow();
        shadow.set_stop_on_new_site(true);
        // One instruction fills the log, as a loop over a buffer can.
        for addr in 0..MAX_VIOLATIONS as u32 {
            shadow.check_guest_access(addr % 0x200, 1, addr >= 0x200);
        }
        while shadow.take_new_site().is_some() {}

        shadow.set_current_pc(0x504);
        shadow.check_guest_access(8, 2, true);
        assert!(shadow.suppressed_count() > 0, "past the cap");
        assert_eq!(shadow.take_new_site().map(|v| v.pc), Some(0x504));
    }

    #[test]
    fn without_a_debugger_no_violation_is_pending() {
        // A run a debugger can attach to, which tracks the sites.
        let mut shadow = access_shadow();
        shadow.track_sites = true;
        shadow.check_guest_access(8, 2, false);
        assert!(!shadow.has_new_site());

        // Turning the stops off drops the pending ones: a debugger that
        // attaches later does not stop at them.
        shadow.set_stop_on_new_site(true);
        shadow.set_current_pc(0x504);
        shadow.check_guest_access(8, 2, false);
        shadow.set_stop_on_new_site(false);
        shadow.set_stop_on_new_site(true);
        assert_eq!(shadow.take_new_site(), None);

        // Nor at a site first hit while it was not attached.
        shadow.set_current_pc(0x500);
        shadow.check_guest_access(12, 2, false);
        assert_eq!(shadow.take_new_site(), None);
    }

    #[test]
    fn guest_access_checks_are_off_unless_asked_for() {
        let mut shadow = ShadowMap::with_ranges(&[(0, 0x1000)]);
        shadow.check_guest_access(0, 4, true);
        shadow.check_guest_access(0xAAAA_4444, 4, false);
        assert_eq!(shadow.violation_count(), 0);

        // Each detector is independent of the other.
        shadow.report_low_memory = true;
        shadow.check_guest_access(0xAAAA_4444, 4, false);
        assert_eq!(shadow.violation_count(), 0, "wild stays off");
        shadow.check_guest_access(0, 4, true);
        assert_eq!(shadow.violation_count(), 1);

        let mut shadow = ShadowMap::with_ranges(&[(0, 0x1000)]);
        shadow.report_wild = true;
        shadow.check_guest_access(0, 4, true);
        assert_eq!(shadow.violation_count(), 0, "low memory stays off");
        shadow.check_guest_access(0xAAAA_4444, 4, false);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn low_memory_accesses_are_reported_with_null_and_vector_sites() {
        let shadow = access_shadow();
        shadow.check_guest_access(0, 2, true);
        shadow.check_guest_access(8, 4, false);
        shadow.check_guest_access(0x101, 1, true);
        shadow.check_guest_access(LOW_MEMORY_GUARD_END - 1, 1, false);

        let v = shadow.violations();
        assert_eq!(v.len(), 4);
        assert_eq!(
            (v[0].kind, v[0].site),
            (ViolationKind::InvalidWrite, Some(AccessSite::NullPointer))
        );
        assert_eq!(
            (v[1].kind, v[1].site),
            (ViolationKind::InvalidRead, Some(AccessSite::NullPointer))
        );
        assert_eq!(
            (v[2].kind, v[2].site),
            (ViolationKind::InvalidWrite, Some(AccessSite::VectorTable))
        );
        assert_eq!(
            (v[3].kind, v[3].site),
            (ViolationKind::InvalidRead, Some(AccessSite::VectorTable))
        );
        assert!(v.iter().all(|v| v.reason.is_none() && v.pc == 0x500));
    }

    #[test]
    fn low_memory_guard_covers_the_vector_table_and_stops_at_the_runtimes_structures() {
        // The user vectors 64-255 (0x100..0x400) are a program's too.
        let shadow = access_shadow();
        shadow.check_guest_access(0x200, 4, false);
        shadow.check_guest_access(0x3FC, 4, true);
        assert_eq!(shadow.violation_count(), 2);
        assert!(
            shadow
                .violations()
                .iter()
                .all(|v| v.site == Some(AccessSite::VectorTable))
        );

        // version.library's node and dos.library's base sit above the
        // table, and C:Version reads the former (the regression the old
        // bound of 0x200 existed for).
        let shadow = access_shadow();
        shadow.check_guest_access(LOW_MEMORY_GUARD_END, 4, false);
        shadow.check_guest_access(crate::dispatch::VERSION_LIBRARY_BASE + 20, 2, false);
        shadow.check_guest_access(crate::dispatch::DOS_LIBRARY_BASE, 4, false);
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn the_abs_exec_base_longword_read_is_allowed_but_nothing_else_at_4() {
        let shadow = access_shadow();
        shadow.check_guest_access(4, 4, false); // move.l 4,a6
        assert_eq!(shadow.violation_count(), 0);

        shadow.check_guest_access(4, 2, false); // a word there is not the idiom
        shadow.check_guest_access(4, 4, true); // and writing it is corruption
        shadow.check_guest_access(6, 2, false);
        assert_eq!(shadow.violation_count(), 3);
    }

    #[test]
    fn supervisor_routines_may_use_the_vector_table_until_they_return() {
        let mut shadow = access_shadow();
        shadow.update_stack_pointer(0x700);
        shadow.begin_supervisor(0x780);
        shadow.check_guest_access(0x2C, 4, true); // installing a vector
        shadow.update_stack_pointer(0x700 - 8); // the routine pushes
        shadow.check_guest_access(0x2C, 4, false);
        assert_eq!(shadow.violation_count(), 0);

        // The RTE pops the frame back to the limit: back to user code.
        shadow.update_stack_pointer(0x780);
        shadow.check_guest_access(0x2C, 4, true);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn a_supervisor_routine_does_not_excuse_a_wild_pointer() {
        let mut shadow = access_shadow();
        shadow.begin_supervisor(0x780);
        shadow.check_guest_access(0xAAAA_4444, 4, false);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn the_cpus_own_vector_fetch_is_not_a_guest_access() {
        let shadow = access_shadow();
        shadow.note_vector_fetch();
        shadow.check_guest_access(0x2C, 4, false);
        assert_eq!(shadow.violation_count(), 0);

        // It excuses exactly one read: the next access is the guest's.
        shadow.check_guest_access(0x2C, 4, false);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn a_vector_fetch_marker_is_consumed_even_with_both_detectors_off() {
        // Otherwise it would outlive the read it was set for and excuse a
        // later real access once a detector is switched on.
        let mut shadow = ShadowMap::with_ranges(&[(0, 0x1000)]);
        shadow.note_vector_fetch();
        shadow.check_guest_access(0x2C, 4, false);
        shadow.report_low_memory = true;
        shadow.check_guest_access(0x2C, 4, false);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn wild_accesses_are_classified_by_where_they_land() {
        let shadow = access_shadow();
        let cases = [
            (0xAAAA_4444, AccessSite::Unmapped),
            (0x1000 + 0x10, AccessSite::PastEndOfRam), // just past the first region
            (0x3000, AccessSite::PastEndOfRam),        // just past the second
            (0xDFF006, AccessSite::HardwareRegisters), // VHPOSR
            (0xBFE001, AccessSite::HardwareRegisters), // CIA-A
            (0xDC0000, AccessSite::HardwareRegisters), // battclock
            (0xF80000, AccessSite::KickstartRom),
            (0xE00000, AccessSite::KickstartRom),
            (0xE80000, AccessSite::ZorroAutoconfig),
        ];
        for (addr, site) in cases {
            shadow.check_guest_access(addr, 2, false);
            let v = shadow.violations();
            let last = v.last().unwrap();
            assert_eq!(last.addr, addr, "{addr:#x}");
            assert_eq!(last.site, Some(site), "{addr:#x}");
            assert_eq!(last.kind, ViolationKind::InvalidRead);
        }
    }

    #[test]
    fn the_gap_between_two_ram_regions_is_unmapped() {
        let shadow = access_shadow();
        shadow.check_guest_access(0x1800, 4, true);
        let v = &shadow.violations()[0];
        assert_eq!(v.kind, ViolationKind::InvalidWrite);
        assert_eq!(v.site, Some(AccessSite::PastEndOfRam));
    }

    #[test]
    fn an_access_straddling_the_end_of_ram_reports_once_at_the_first_bad_byte() {
        let shadow = access_shadow();
        shadow.check_guest_access(0x0FFE, 4, true); // 0xFFE,0xFFF mapped; 0x1000,0x1001 not
        let v = shadow.violations();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].addr, 0x1000);
        assert_eq!(v[0].size, 4);
    }

    #[test]
    fn two_adjacent_ram_regions_do_not_make_a_straddling_access_wild() {
        let mut shadow = ShadowMap::with_ranges(&[(0x1000, 0x2000), (0x2000, 0x3000)]);
        shadow.report_wild = true;
        shadow.check_guest_access(0x1FFE, 4, false);
        assert_eq!(shadow.violation_count(), 0);
    }

    #[test]
    fn access_site_reports_read_naturally_and_repeat_hits_are_counted() {
        let shadow = access_shadow();
        for _ in 0..3 {
            shadow.check_guest_access(0xAAAA_4444, 4, false);
        }
        shadow.check_guest_access(0, 4, true);
        let report = shadow.report();
        assert!(
            report.contains(
                "invalid 4-byte read at 0xaaaa4444 (not backed by any memory) from PC 0x00000500 (3 hits)"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "invalid 4-byte write at 0x00000000 (NULL pointer or small offset from one)"
            ),
            "{report}"
        );
    }

    #[test]
    fn many_wild_accesses_from_one_pc_roll_up_with_their_site() {
        let shadow = access_shadow();
        for i in 0..6u32 {
            shadow.check_guest_access(0xDFF000 + i * 2, 2, false);
        }
        let report = shadow.report();
        assert!(
            report.contains("6 invalid 2-byte reads (hardware register window; no custom chips here), addresses 0x00dff000-0x00dff00a"),
            "{report}"
        );
    }

    #[test]
    fn heap_violations_do_not_gain_a_site() {
        // The new field is only for the two new classes.
        let mut shadow = ShadowMap::new(16);
        shadow.mark_unaddressable(8, 4, PoisonReason::Redzone);
        shadow.check_read(8, 1);
        assert_eq!(shadow.violations()[0].site, None);
        assert!(!shadow.report().contains("NULL"));
    }

    #[test]
    fn a_stale_vector_fetch_marker_does_not_outlive_its_instruction() {
        // If the read the marker was set for never reaches the bus (a
        // fault), the next instruction's first access is the guest's.
        let mut shadow = access_shadow();
        shadow.note_vector_fetch();
        shadow.set_current_pc(0x504);
        shadow.check_guest_access(0, 4, true);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn dummy_reads_are_excused_like_check_read_does() {
        let shadow = access_shadow();
        shadow.set_movem_dummy_read(Some(0x1000)); // just past the first region
        shadow.check_guest_access(0x1000, 2, false);
        shadow.set_movem_dummy_read(None);
        assert_eq!(shadow.violation_count(), 0);

        // A CLR's look at its destination, but not its store.
        shadow.set_clr_dummy_read_pending(true);
        shadow.check_guest_access(0, 4, false);
        assert_eq!(shadow.violation_count(), 0);
        shadow.check_guest_access(0, 4, true);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn a_supervisor_routine_that_rtes_elsewhere_still_ends_its_exemption() {
        // The routine ended by popping its frame (the SP reaching the
        // limit), wherever the RTE went -- a return-address test would
        // never see this and leave the check off for the rest of the run.
        let mut shadow = access_shadow();
        shadow.begin_supervisor(0x780);
        shadow.update_stack_pointer(0x700);
        shadow.check_guest_access(0x2C, 4, true);
        assert_eq!(shadow.violation_count(), 0);
        shadow.update_stack_pointer(0x780);
        shadow.check_guest_access(0x2C, 4, true);
        assert_eq!(shadow.violation_count(), 1);
    }

    #[test]
    fn nested_supervisor_routines_unwind_one_level_at_a_time() {
        let mut shadow = access_shadow();
        shadow.begin_supervisor(0x780); // outer
        shadow.begin_supervisor(0x740); // inner, called from the outer
        shadow.update_stack_pointer(0x740); // inner returns
        shadow.check_guest_access(0x2C, 4, true);
        assert_eq!(
            shadow.violation_count(),
            0,
            "the outer routine is still running"
        );
        shadow.update_stack_pointer(0x780);
        shadow.check_guest_access(0x2C, 4, true);
        assert_eq!(shadow.violation_count(), 1);
    }
}
