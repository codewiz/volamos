//! `exec.library` task/signal basics, `dos.library` `CheckSignal`, and
//! host `SIGINT`/`SIGTERM` -> `SIGBREAKF_CTRL_C` delivery (Phase 3 stage
//! 5).
//!
//! # The "current task"
//!
//! `volamos` is single-threaded, and was single-tasking until issue
//! #121's cooperative scheduler ([`crate::taskswitch`]). Per
//! `docs/plan.md`'s Phase 3 scope ("`FindTask(NULL)`, `SetSignal`,
//! `Wait`, `SetExcept` minimally"), [`create_current_task`] allocates
//! one real, guest-visible `struct Task` (`<exec/tasks.h>`,
//! `sizeof(struct Task)` = 92 bytes, inside a `struct Process`) on the
//! guest heap at [`crate::dispatch::Runtime::new`] time, and every
//! handler in this module reads/writes the *running* task's struct
//! directly. Its address is threaded through
//! [`crate::dispatch::HandlerContext::current_task`] (alongside
//! `heap`/`registry`/`dos`, the same pattern every other per-run host
//! state already uses), and changes when the scheduler switches tasks.
//! Further tasks come from `dos.library`'s `CreateNewProc`
//! ([`spawn_process`], a `struct Process` this module builds) and from
//! `exec.library`'s `AddTask` ([`add_task_handler`], a plain `struct
//! Task` the guest built -- amiga.lib's `CreateTask`, issue #461); the
//! only way out is the task-exit stub, `RemTask`, or the program's own
//! exit, which abandons whatever tasks are still alive.
//!
//! ## State authority: guest memory is the single source of truth
//!
//! Unlike `dos.library`'s [`crate::dosfile::DosState`] (host-side state
//! mirrored into guest structs), this module keeps **no** separate
//! host-side copy of signal state at all -- `tc_SigAlloc`/`tc_SigWait`/
//! `tc_SigRecvd`/`tc_SigExcept` living in guest memory *are* the state.
//! Every handler below reads the current value straight out of guest
//! memory, computes the new value, and writes it straight back. This is
//! simpler than a host-mirrored design (no synchronization to get
//! wrong), and it means a guest program that peeks at its own task
//! struct's signal fields directly (rather than going exclusively
//! through `SetSignal`/`Wait`/...) sees exactly the same bytes a real
//! kernel would have left there -- the same "guest memory is
//! authoritative" choice `execlist.rs` already makes for `struct List`/
//! `struct MsgPort`.
//!
//! ## `struct Task` fields this module maintains
//!
//! ```text
//! struct Task {
//!     struct Node tc_Node;        +0   (14 bytes; only ln_Type/ln_Name set)
//!     UBYTE  tc_Flags;            +14  (never written; stays 0)
//!     UBYTE  tc_State;            +15  TS_READY written by AddTask, then
//!                                       TS_RUN/TS_READY/TS_WAIT kept by
//!                                       TaskScheduler::sync_exec_lists
//!     BYTE   tc_IDNestCnt;        +16  written only for a tc_Launch hook
//!                                       (crate::execlaunch); else 0
//!     BYTE   tc_TDNestCnt;        +17  as tc_IDNestCnt
//!     ULONG  tc_SigAlloc;         +18  MAINTAINED (AllocSignal/FreeSignal)
//!     ULONG  tc_SigWait;          +22  MAINTAINED (Wait, best-effort)
//!     ULONG  tc_SigRecvd;         +26  MAINTAINED (SetSignal/Wait/Signal/
//!                                       CheckSignal/host-break folding)
//!     ULONG  tc_SigExcept;        +30  MAINTAINED (SetExcept; never
//!                                       actually delivered -- see below)
//!     UWORD  tc_TrapAlloc;        +34  MAINTAINED (AllocTrap/FreeTrap)
//!     UWORD  tc_TrapAble;         +36  (never written; stays 0)
//!     APTR   tc_ExceptData;       +38  (never written; stays 0)
//!     APTR   tc_ExceptCode;       +42  (never written; stays 0)
//!     APTR   tc_TrapData;         +46  (never written; stays 0)
//!     APTR   tc_TrapCode;         +50  ExecBase.TaskTrapCode at creation
//!                                       (AddTask: if NULL); READ when a
//!                                       CPU exception reaches exec's trap
//!                                       entry stubs
//!     APTR   tc_SPReg;            +54  READ by AddTask (where the new
//!                                       task's initial stack starts);
//!                                       never written -- suspended
//!                                       tasks' registers live host-side
//!                                       in crate::taskswitch, not here
//!     APTR   tc_SPLower;          +58  MAINTAINED (Phase 3 stage 6: set
//!                                       at task creation to the run's
//!                                       stack region, updated by
//!                                       StackSwap)
//!     ULONG  tc_SPUpper;          +62  MAINTAINED (ditto)
//!     APTR   tc_Switch;           +66  READ at every switch (TF_SWITCH)
//!     APTR   tc_Launch;           +70  READ at every switch (TF_LAUNCH)
//!     struct List tc_MemEntry;    +74  NewList'ed by AddTask if zeroed;
//!                                       walked and FreeEntry'd by
//!                                       RemTask
//!     APTR   tc_UserData;         +88  (never touched)
//!     ...                          92  (sizeof(struct Task); tc_Trap and
//!                                       the Suspend/Resume hooks in
//!                                       between are zeroed once at
//!                                       creation and never read)
//! };
//! ```
//!
//! Offsets above were verified field-by-field against the real
//! `<exec/tasks.h>` `struct Task` layout (`struct Node tc_Node` (14
//! bytes) + `UBYTE`/`UBYTE`/`BYTE`/`BYTE`/`ULONG`/`ULONG`/`ULONG`/`ULONG`
//! running 0..34, then `UWORD tc_TrapAlloc`/`UWORD tc_TrapAble` at
//! 34/36, `APTR tc_ExceptData`/`tc_ExceptCode`/`tc_TrapData`/`tc_TrapCode`
//! at 38/42/46/50, `APTR tc_SPReg` at 54, `APTR tc_SPLower` at 58,
//! `ULONG tc_SPUpper` at 62) -- not just inferred from padding.
//!
//! # `StackSwap`
//!
//! [`stack_swap_handler`] implements `exec.library`'s `StackSwap` (LVO
//! -732): `A0` points to a guest `struct StackSwapStruct { APTR
//! stk_Lower; ULONG stk_Upper; APTR stk_Pointer; }` (offsets 0/4/8). Real
//! `StackSwap` does a plain swap: the task's `A7`/`tc_SPLower`/
//! `tc_SPUpper` exchange places with the struct's `stk_Pointer`/
//! `stk_Lower`/`stk_Upper`, so the struct ends up holding the *old*
//! stack -- calling `StackSwap` again with the same struct swaps back.
//!
//! There's a wrinkle specific to how this runtime dispatches library
//! calls (see `crate::dispatch`'s module docs): the guest's `jsr
//! -732(a6)` pushed a return address onto the *old* stack before
//! trapping into [`stack_swap_handler`], and [`crate::dispatch::Runtime::
//! run`] performs the matching `rts` itself, generically, *after* the
//! handler returns -- by popping a return address off of whatever `A7`
//! happens to be at that point. If [`stack_swap_handler`] simply set
//! `A7` to the new stack's pointer and returned, that generic `rts`
//! would pop garbage off the *new* stack (which has no return address on
//! it) instead of the real one. So the handler does what the real
//! assembly-language `StackSwap` implementation does: it reads the
//! return address off the *old* `A7` itself before swapping anything,
//! then -- after updating the struct and the task's `tc_SPLower`/
//! `tc_SPUpper` -- pushes that same return address onto the *new* stack
//! and sets `A7` to point at it. The generic post-handler `rts` in
//! `Runtime::run` then pops it from the new stack exactly as it would
//! any other call's return address, landing the guest back at its
//! caller with `A7` now equal to the new stack's `stk_Pointer` (matching
//! real `StackSwap`'s visible effect on the caller).
//!
//! One more detail matters for a *second* `StackSwap` call (the
//! swap-back) to work: every `stk_Pointer` this handler reads or writes
//! is kept in "nothing pending" form -- the same convention the guest
//! itself uses when it first hands `StackSwap` a fresh stack (just its
//! plain top address, with no return address sitting there yet). `A7`
//! at handler-entry time, by contrast, still addresses the *just-popped*
//! return-address slot from this very call's own `jsr` -- so the value
//! saved into the struct is `A7 + 4`, not `A7` itself. Saving the
//! unadjusted `A7` would leave that slot's now-stale word behind for a
//! *later* `StackSwap` call to misread as if it were still a pending
//! return address, corrupting the swap-back (caught by this module's own
//! `stack_swap_switches_stack_*` tests during development). With the `+
//! 4` adjustment, both halves of a round trip and the caller-supplied
//! initial `stk_Pointer` all agree on the same invariant, and pushing a
//! fresh return address always means "decrement by 4 from a
//! nothing-pending pointer, whichever stack it names."
//!
//! [`stack_swap_handler`] sanity-checks `stk_Lower`/`stk_Upper`/
//! `stk_Pointer` before touching anything, and fails loudly right at
//! the call site on a corrupted or never-initialized
//! `StackSwapStruct` -- found worth adding after a separate tool built
//! on this runtime hit exactly that confusion: a bad struct otherwise
//! runs on silently (A7 lands on garbage, the generic post-dispatch
//! `rts` pops whatever happens to be there) until the failure surfaces
//! as something far removed from this call site, most often
//! [`crate::dispatch::DispatchError::EmptyContinuationStack`].
//!
//! # Stack-overflow detection
//!
//! `Runtime::check_stack` is `Runtime::run`'s guard against the "stack-
//! overflow bug class vamos is known to hit" (`docs/plan.md`'s Phase 3
//! scope): it compares `A7` against the current task's `tc_SPLower`/
//! `tc_SPUpper`, read fresh from guest memory (so it sees whatever
//! `StackSwap` last set them to), and fails loudly via
//! [`crate::dispatch::DispatchError::StackOverflow`] if `A7` has run
//! outside those bounds, instead of letting the guest silently corrupt
//! whatever memory happens to sit past its stack. Like the host-break
//! poll above, this is only checked once per dispatched trap -- a tight,
//! call-free guest loop that blows its stack and never calls a library
//! function again won't be caught. It's also, by construction, never
//! confused by the brief window *inside* [`stack_swap_handler`] itself
//! where `A7` and `tc_SPLower`/`tc_SPUpper` are momentarily about to
//! change: the check only ever runs at the top of `Runtime::run`'s loop,
//! before a handler is invoked, at which point both the stack pointer
//! and the bounds always describe the *same* stack (either the old one,
//! pre-swap, or the new one, post-swap) -- never a torn mix of the two.
//!
//! `tc_Node.ln_Type` is set to [`NT_PROCESS`] -- the current task is a
//! CLI process, and startup code such as DICE's checks for that before
//! reading the `pr_*` fields -- and `tc_Node.ln_Name` points to a
//! heap-allocated, NUL-terminated process name string -- both set once
//! at creation and never changed. `tc_Node.ln_Succ`/`ln_Pred`/`ln_Pri` stay
//! `0`: this fake task is never linked onto any exec task list (there is
//! no such list in this runtime).
//!
//! # `FindTask`
//!
//! `FindTask(NULL)` (`A1` = 0) returns the current task's guest address.
//! `FindTask("some name")` searches the running task's name, then
//! `ExecBase->TaskReady` and `TaskWait` -- the order and lists real exec
//! uses, case-sensitively, first match -- which
//! [`crate::taskswitch::TaskScheduler::sync_exec_lists`] keeps holding every
//! other task. It used to return `0` for every name, when those lists were
//! empty.
//!
//! # `Wait`: trapping unrunnable blocking waits
//!
//! In a real, multitasking AmigaOS, `Wait()` suspends the calling task
//! until another task or an interrupt signals one of the requested bits.
//! There is no other task here, and no interrupt delivery except the host
//! break folded in from [`fold_pending_host_break`] -- so a `Wait` on
//! signals that aren't (and can never become) pending would deadlock the
//! host process forever. [`wait_handler`] therefore: folds in any pending
//! host break first, then if any requested signal is already pending,
//! clears and returns exactly that subset (matching real `Wait`'s own
//! contract -- it returns the *satisfied* subset, not the full request);
//! otherwise it fails loudly with [`DispatchError::HandlerFailed`] rather
//! than hanging. This mirrors vamos's own approach of trapping unrunnable
//! blocking waits instead of silently deadlocking the emulator.
//!
//! # `SetExcept`: tracked but never delivered
//!
//! [`set_except_handler`] maintains `tc_SigExcept` (the mask of signals
//! that would trigger the task's exception handler, `tc_ExceptCode`, on a
//! real kernel) and returns the old value, matching real `SetExcept`'s
//! contract -- but this runtime has no exception-handler-invocation
//! mechanism at all, so exceptions are simply never delivered. Tracked
//! anyway (rather than being a pure no-op) so a guest program that reads
//! `tc_SigExcept` back sees a consistent value.
//!
//! # Host `SIGINT`/`SIGTERM` -> `SIGBREAKF_CTRL_C`
//!
//! Real AmigaOS Shells map Ctrl-C at the keyboard to
//! `SIGBREAKF_CTRL_C` (bit 12, `0x00001000`) delivered to the running
//! process; `volamos` maps the host equivalent (an actual Ctrl-C/SIGINT
//! at the host terminal) onto the same guest signal.
//! [`install_host_break_handler`] installs minimal host signal handlers
//! -- gated `#[cfg(unix)]`, a no-op on any other platform -- that are
//! *not* installed automatically by [`crate::dispatch::Runtime::new`]
//! (that would hijack the test runner's own `SIGINT` handling for every
//! unit test in this crate), only by an explicit call, which
//! `crates/volamos/src/main.rs` makes once at CLI startup.
//!
//! The SIGINT handler does nothing but set an atomic flag
//! ([`PENDING_HOST_BREAK`]). [`fold_pending_host_break`] is the only
//! thing that ever consults it: it atomically takes-and-clears it, and
//! if it was set, ORs [`SIGBREAKF_CTRL_C`] into the *main* task's
//! `tc_SigRecvd` (the CLI process owns Ctrl-C, not whichever task is
//! running) and wakes it if it is blocked in a matching `Wait`.
//! [`crate::dispatch::Runtime::run`] calls it once per dispatched
//! library call (right before building the
//! [`crate::dispatch::HandlerContext`] for the trapped call), and
//! [`wait_handler`]/[`check_signal_handler`] each also call it
//! themselves before consulting `tc_SigRecvd`, so a `Wait`/`CheckSignal`
//! invoked directly (bypassing the run loop, as this module's own tests
//! do) still sees a break that was set on the flag directly.
//!
//! ## Polling granularity, and forced termination
//!
//! Since the flag is only ever folded in at a dispatched library-call
//! boundary, a guest program running a tight, call-free compute loop
//! (no library calls at all) will not observe a host break until its
//! *next* library call, however long that takes -- there is no
//! instruction-level or timer-driven check. Real hardware interrupts
//! preempt at any instruction; this runtime only checks at
//! trap-dispatch time.
//!
//! That polling gap means a guest that never makes a library call can
//! never be asked to break cooperatively, so two signals bypass the
//! flag entirely and terminate the host process immediately via `_exit`
//! (async-signal-safe, unlike [`std::process::exit`], and consistent
//! with what an already-hung guest gets from `SIGKILL` today -- no
//! guest or host cleanup runs either way):
//!
//! - `SIGTERM` always does this on receipt. It means "terminate", not
//!   "ask nicely" -- there is no cooperative delivery for it at all.
//! - A *second* `SIGINT` does this if it arrives while a first one is
//!   still pending (i.e. [`PENDING_HOST_BREAK`] is already set, meaning
//!   it hasn't been folded into any task yet) -- the double-Ctrl-C
//!   "I mean it" convention most interpreters use. A single `SIGINT`
//!   still only requests a cooperative break, as before.
//!
//! Both exit with the shell's usual `128 + signum` code for a
//! signal-terminated process (143 for `SIGTERM`, 130 for a forced
//! `SIGINT`).

use std::sync::atomic::{AtomicBool, Ordering};

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{
    DOS_LIBRARY_BASE, DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable,
    TIMER_DEVICE_BASE,
};
use crate::execlist::{LN_NAME, LN_TYPE, init_msg_port_fields};
use crate::guestmem::{GuestHeap, bptr_from_addr, write_bstr, write_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::lvos::exec::EXEC_LVOS;
use crate::memory::AddressSpace;
use crate::taskswitch::TaskScheduler;

// --- struct Task field offsets (bytes from the task's own address) ---
// tc_Node (struct Node, offset 0..14) reuses execlist.rs's LN_* offsets
// -- struct Task literally embeds struct Node as its first member.

/// The status register a new task starts with: user mode, no condition codes,
/// all interrupts enabled (issue #422).
pub(crate) const USER_SR: u16 = 0x0000;

/// `tc_Flags`: `UBYTE`, offset 14. Never written by this module.
pub const TC_FLAGS: u32 = 14;
/// `tc_State`: `UBYTE`, offset 15. Never written by this module.
pub const TC_STATE: u32 = 15;
/// `tc_IDNestCnt`: `BYTE`, offset 16. Never written by this module.
pub const TC_IDNESTCNT: u32 = 16;
/// `tc_TDNestCnt`: `BYTE`, offset 17. Never written by this module.
pub const TC_TDNESTCNT: u32 = 17;
/// `tc_SigAlloc`: `ULONG`, offset 18. Maintained by [`alloc_signal_handler`]/
/// [`free_signal_handler`].
pub const TC_SIGALLOC: u32 = 18;
/// `tc_SigWait`: `ULONG`, offset 22. Maintained (best-effort) by
/// [`wait_handler`].
pub const TC_SIGWAIT: u32 = 22;
/// `tc_SigRecvd`: `ULONG`, offset 26. Maintained by [`set_signal_handler`]/
/// [`wait_handler`]/[`signal_handler`]/[`check_signal_handler`]/
/// [`fold_pending_host_break`].
pub const TC_SIGRECVD: u32 = 26;
/// `tc_SigExcept`: `ULONG`, offset 30. Maintained by
/// [`set_except_handler`]; never actually delivered -- see module docs.
pub const TC_SIGEXCEPT: u32 = 30;
/// `tc_TrapAlloc`: `UWORD`, offset 34, bit N for `TRAP #N`. Maintained by
/// [`alloc_trap_handler`]/[`free_trap_handler`]. As on AmigaOS it does not
/// filter anything: a `TRAP #n` reaches `tc_TrapCode` either way.
pub const TC_TRAPALLOC: u32 = 34;
/// `tc_TrapCode`: `APTR`, offset 50 -- the task's trap code, which every
/// CPU exception with no handler of its own in the vector table reaches
/// (see `crate::dispatch::TRAP_ENTRY_STUBS_ADDR`). A task starts with
/// `ExecBase.TaskTrapCode`; `AddTask` fills a NULL one in from there.
pub const TC_TRAPCODE: u32 = 50;
/// `tc_SPReg`: `APTR`, offset 54 -- the task's saved stack pointer. Only
/// read by this module, by [`add_task_handler`]: `AddTask` builds the new
/// task's initial stack "starting at the SPREG location specified in the
/// task control block (not from SPUPPER)" (NDK 3.2 `exec.doc`). Never
/// written back on a switch -- the scheduler keeps every suspended
/// task's registers host-side ([`crate::taskswitch`]).
pub const TC_SPREG: u32 = 54;
/// `tc_SPLower`: `APTR`, offset 58 -- verified against `<exec/tasks.h>`,
/// see the module docs' "`struct Task` fields this module maintains"
/// section. The current task's stack region's lowest valid address.
/// Maintained by [`create_current_task`] and [`stack_swap_handler`].
pub const TC_SPLOWER: u32 = 58;
/// `tc_SPUpper`: `ULONG`, offset 62 (per `<exec/tasks.h>`; despite the
/// name, it's declared `ULONG` there, not `APTR`, though this module
/// treats it as a plain address either way). The current task's stack
/// region's address one past the highest valid address. Maintained by
/// [`create_current_task`] and [`stack_swap_handler`].
pub const TC_SPUPPER: u32 = 62;
/// `tc_Switch`: `APTR` (a function pointer), offset 66 -- immediately
/// after `tc_SPUpper`. Called on the task *losing* the CPU at a switch
/// (issue #237), if [`TF_SWITCH`] is set in `tc_Flags`. Never written
/// by this module -- only read, by `crate::dispatch`'s switch
/// machinery.
pub const TC_SWITCH_OFFSET: u32 = 66;
/// `tc_Launch`: `APTR`, offset 70 -- immediately after `tc_Switch`.
/// Called on the task *getting* the CPU at a switch, if [`TF_LAUNCH`]
/// is set. Same read-only treatment as `tc_Switch`.
pub const TC_LAUNCH_OFFSET: u32 = 70;

/// `tc_MemEntry`: `struct List`, offset 74 (`tc_Launch` 70 + 4), 14 bytes,
/// then `tc_UserData` at 88 and `sizeof(struct Task)` = 92. "Allocated
/// memory. Freed by RemTask()" (`<exec/tasks.h>`): amiga.lib's
/// `CreateTask` hangs the `AllocEntry` result holding the TCB and stack
/// here, and [`rem_task_handler`] `FreeEntry`s every list on it.
pub const TC_MEMENTRY: u32 = 74;

/// `tc_State` value `TS_READY` (`<exec/tasks.h>`): on a ready queue,
/// not running. Written at `AddTask` -- see [`add_task_handler`] -- and,
/// with [`TS_RUN`] and [`TS_WAIT`], kept by
/// [`crate::taskswitch::TaskScheduler::sync_exec_lists`].
pub const TS_READY: u8 = 3;
/// `tc_State` value `TS_RUN` (`<exec/tasks.h>`): the running task.
pub const TS_RUN: u8 = 2;
/// `tc_State` value `TS_WAIT`: on `ExecBase->TaskWait`, blocked.
pub const TS_WAIT: u8 = 4;

/// `TF_SWITCH` (bit 6, `0x40`) in `tc_Flags`, per `<exec/tasks.h>`:
/// "call `tc_Switch` when this task loses the CPU." Real thread-local
/// storage and newlib's per-task `errno` rely on this and
/// [`TF_LAUNCH`] (issue #237) -- a task switch that doesn't honor them
/// leaves a thread's `tc_Switch`/`tc_Launch` never called, so whatever
/// global pointer they update (e.g. the active task's TLS block) keeps
/// pointing at the previous task's.
pub const TF_SWITCH: u8 = 1 << 6;
/// `TF_LAUNCH` (bit 7, `0x80`): "call `tc_Launch` when this task gets
/// the CPU." See [`TF_SWITCH`]'s doc.
pub const TF_LAUNCH: u8 = 1 << 7;

/// `sizeof(struct Task)` per `<exec/tasks.h>`.
pub const TASK_STRUCT_SIZE: u32 = 92;

// --- struct Process fields this module maintains beyond struct Task
// (`<dos/dosextens.h>`: `struct Process { struct Task pr_Task; struct
// MsgPort pr_MsgPort; WORD pr_Pad; BPTR pr_SegList; ... BPTR pr_CLI;
// ... }`) -- offsets verified field-by-field against a primary NDK
// source, the same methodology `crate::dispatch`'s `EXEC_BASE_*`
// offsets use.

/// `pr_MsgPort`: `struct MsgPort`, immediately after the embedded
/// `struct Task` -- offset [`TASK_STRUCT_SIZE`] (92). Found needed
/// while running the real `AmiSnap` binary (Simon's own project,
/// `~/src/amisnap`, linked with libnix): its startup code's classic
/// Workbench-vs-CLI detection idiom reads `pr_CLI` (see
/// [`PR_CLI_OFFSET`]) and, only if that's `NULL` (a real Workbench
/// launch), does `WaitPort(&pr_MsgPort)` for the `WBStartup` message --
/// this runtime never delivers one, so `pr_CLI` must be non-`NULL` for
/// any libnix/SAS-C-style CLI-launched program (which is what running
/// a binary through this runtime actually represents) to avoid that
/// branch and never call `WaitPort` on this port at all. Still
/// initialized as a real, valid (if perpetually empty) `MsgPort` via
/// [`init_msg_port_fields`] regardless, in case some other real binary
/// legitimately posts to or waits on its own process port.
pub const PR_MSGPORT_OFFSET: u32 = TASK_STRUCT_SIZE;
/// `pr_CLI`: `BPTR`, offset 172 (`pr_Task` 92 + `pr_MsgPort` 34 +
/// `pr_Pad` 2 + `pr_SegList` 4 + `pr_StackSize` 4 + `pr_GlobVec` 4 +
/// `pr_TaskNum` 4 + `pr_StackBase` 4 + `pr_Result2` 4 + `pr_CurrentDir`
/// 4 + `pr_CIS` 4 + `pr_COS` 4 + `pr_ConsoleTask` 4 +
/// `pr_FileSystemTask` 4 = 172). `0` means "not running under a CLI"
/// (a real Workbench launch); this runtime sets it to a real,
/// heap-allocated (if otherwise empty) `struct CommandLineInterface`
/// instead -- see [`PR_MSGPORT_OFFSET`]'s doc for why, and
/// [`crate::dosfile::cli_handler`] (`dos.library`'s `Cli()`, which
/// just returns this same field) for the guest-visible read path.
pub const PR_CLI_OFFSET: u32 = 172;
/// `pr_CurrentDir`: `BPTR`, offset 152 (`pr_StackBase` 144 +
/// `pr_Result2` 4 + 4 -- the field immediately before `pr_CIS`). The lock `CurrentDir`
/// installed, `0` meaning the boot volume's root. Startup code and
/// ports that read it directly instead of calling `CurrentDir` twice
/// (e.g. a `getcwd()` that does `NameFromLock(pr_CurrentDir)`) saw `0`
/// -- `SYS:` -- forever while it went unwritten. Written by
/// [`crate::doslock`]'s `CurrentDir` handler.
pub const PR_CURRENT_DIR_OFFSET: u32 = 152;
/// `pr_CIS`: `BPTR`, offset 156 (`pr_CLI` 172 - `pr_FileSystemTask` 4 -
/// `pr_ConsoleTask` 4 - `pr_COS` 4 - `pr_CIS` 4). The process's current
/// input handle, the same one `Input()` returns: startup code that reads
/// it directly (DICE's) instead of calling `Input()` gets no stdin when
/// it is `0`. Written at creation and by `SelectInput`.
pub const PR_CIS_OFFSET: u32 = 156;
/// `pr_COS`: `BPTR`, offset 160. As [`PR_CIS_OFFSET`], for `Output()` and
/// `SelectOutput`.
pub const PR_COS_OFFSET: u32 = 160;
/// `pr_ConsoleTask`: `APTR`, offset 164, the console handler's port, which
/// `Open("*")` reaches. Set to the port the standard handles' `fh_Type`
/// already names: startup code that opens its own stderr (DICE's) only
/// does so when this is non-`NULL`.
pub const PR_CONSOLE_TASK_OFFSET: u32 = 164;
/// `pr_ReturnAddr`: `APTR`, offset 176 (`pr_CLI` 172 + 4). Per the
/// `RunCommand`/`CreateNewProc` convention real AmigaOS uses (and
/// `ixemul.library`'s startup code, `ix_init.c`, relies on): it points
/// at a longword holding the process's reserved stack size in bytes,
/// which sits **above** the return address the process's outermost
/// `rts` lands on -- that return address is at `pr_ReturnAddr - 4`,
/// which is also the process's initial `sp`:
///
/// ```text
/// pr_ReturnAddr - 4   [return address]            <- sp at entry
/// pr_ReturnAddr       [reserved stack size]
/// pr_ReturnAddr + 4   [caller's stack pointer]
/// ```
///
/// Readers derive the process's stack bounds from it two ways:
/// `lower = pr_ReturnAddr - size` exactly (libnix's `__init_stk`,
/// `sources/stack/init_stk.c`), or `upper = pr_ReturnAddr + 8`,
/// `lower = upper - size` -- 8 bytes conservative, as on real AmigaOS,
/// where those two longwords above the size are part of the stack
/// allocation too. Left at `0`, ixemul's `get_stack_size()`/
/// stack-extension code computed both bounds from address `0` instead
/// and its `CopyMem` of the live frame onto the "extended" stack
/// overwrote the real one.
///
/// The ordering is load-bearing in the other direction too: vbcc's
/// resident startup (`minres.o`) stashes its data block at entry
/// `sp - 4` and reads it back from `pr_ReturnAddr - 8` on exit (and
/// `_geta4` finds it the same way), so the inverted layout this
/// runtime built before issue #279 -- size below the return address --
/// made it `FreeMem` an address 8 bytes off. AROS's m68k
/// `AOS_CallEntry` (`arch/m68k-all/dos/callentry.S`) builds the frame
/// documented above; the same program runs clean on real AmigaOS 3.x
/// under MuForce.
///
/// Written once, at creation, by [`crate::dispatch::Runtime::new`]
/// (not this function -- it's part of the stack region's own layout,
/// not the fake task struct's static fields, so it's naturally set
/// alongside the exit-stub write, see
/// [`crate::dispatch::EXIT_STUB_ADDR`]). Found needed running a real
/// `ixemul.library` 80.1-linked program (issue #178); frame order
/// fixed for vbcc `minres.o` (issue #279).
pub const PR_RETURNADDR_OFFSET: u32 = 176;
/// `pr_HomeDir`: `BPTR`, offset 188 (`pr_CLI` 172 + 4, `pr_ReturnAddr`
/// 176, `pr_PktWait` 180, `pr_WindowPtr` 184, `pr_HomeDir` 188). A lock
/// on the directory the running program was loaded from, or `0` if
/// none exists (resident/ROM commands, shell built-ins) -- used to
/// resolve the `PROGDIR:` pseudo-assign and returned by
/// `GetProgramDir()`/set by `SetProgramDir()` (RKRM `processes.md`).
/// Left `0` by [`create_current_task`] itself (set later, once a `Vfs`
/// exists to resolve the launched binary's own host directory back to
/// an Amiga path -- see [`crate::dispatch::Runtime::set_program_dir`],
/// called once from `crates/volamos/src/main.rs` after `set_vfs`).
/// Found needed running the real SAS/C `sc` compiler (issue #17).
pub const PR_HOMEDIR_OFFSET: u32 = 188;
/// `pr_WindowPtr`: `APTR`, offset 184 (`pr_PktWait` 180 + 4). The window
/// DOS puts its requesters on; `-1` means none.
pub const PR_WINDOW_PTR_OFFSET: u32 = 184;
/// `pr_Flags`: `LONG`, offset 192 (`pr_HomeDir` 188 + 4). DOS's own flags
/// for the process: the `PRF_CLOSE*` bits say which standard handles it
/// closes when the process ends.
pub const PR_FLAGS_OFFSET: u32 = 192;
/// `pr_CES`: `BPTR`, offset 224 (`pr_LocalVars`, a 12-byte `struct
/// MinList`, at 208, then `pr_ShellPrivate` 220). The error stream, or
/// `0` to use `pr_COS`.
pub const PR_CES_OFFSET: u32 = 224;
/// `pr_LocalVars`: `struct MinList`, offset 208. Holds the `struct
/// LocalVar` of each of the process's local variables, sorted by name
/// (see `crate::dosvar`).
pub const PR_LOCALVARS_OFFSET: u32 = 208;
/// `PRF_FREECURRDIR`: unlock `pr_CurrentDir` at exit. Set when
/// `CreateNewProc` installs a non-`ZERO` current directory (RKRM
/// *AmigaDOS Manual*, "Process Flags"); a `NP_CurrentDir` of `0` leaves
/// it clear.
pub const PRF_FREECURRDIR: u32 = 1 << 1;
/// `PRF_CLOSEINPUT`, per `<dos/dosextens.h>`: close `pr_CIS` at exit.
pub const PRF_CLOSEINPUT: u32 = 1 << 3;
/// `PRF_CLOSEOUTPUT`: close `pr_COS` at exit.
pub const PRF_CLOSEOUTPUT: u32 = 1 << 4;
/// `PRF_CLOSEERROR`: close `pr_CES` at exit.
pub const PRF_CLOSEERROR: u32 = 1 << 6;
/// `pr_ExitCode`: `APTR`, offset 196 (`pr_Flags` 192 + 4): code DOS calls
/// when the process ends (`NP_ExitCode`), with the process's return code
/// in `D0` and `pr_ExitData` in `D1`.
pub const PR_EXITCODE_OFFSET: u32 = 196;
/// `pr_ExitData`: `ULONG`, offset 200: the `NP_ExitData` argument for
/// [`PR_EXITCODE_OFFSET`]'s routine.
pub const PR_EXITDATA_OFFSET: u32 = 200;
/// `cli_ReturnCode`: `LONG`, offset 12 within `struct
/// CommandLineInterface` (`cli_Result2` 0, `cli_SetName` 4,
/// `cli_CommandDir` 8): the return code of the last command the CLI ran.
/// A process with its own CLI has it set to its return code as it ends.
pub(crate) const CLI_RETURN_CODE_OFFSET: u32 = 12;
/// `cli_CommandDir`: `BPTR`, offset 8 within `struct CommandLineInterface`:
/// the head of the command search path, a chain of two-longword nodes
/// (`BPTR` next, `BPTR` lock on a directory) that the `Path` command edits.
pub(crate) const CLI_COMMAND_DIR_OFFSET: u32 = 8;
/// `pr_Arguments`: `STRPTR`, offset 204 (`pr_HomeDir` 188 + 4, `pr_Flags`
/// 192, `pr_ExitCode` 196, `pr_ExitData` 200, `pr_Arguments` 204). Per
/// `<dos/dosextens.h>`: "Arguments passed to the process at start".
/// This runtime already builds the exact same command-line buffer for
/// `A0`/`D0` at process entry (see `crate::dispatch::Runtime::new`) --
/// `pr_Arguments` just needs to point at it too, since a real
/// AmigaOS process (via `RunCommand`/`CreateNewProc`) gets both: A0/D0
/// are the entry-time convention a `crt0` reads once at startup, but
/// `pr_Arguments` is the same string surviving in the process struct
/// for any code to re-read later (e.g. after `A0`/`D0` have long since
/// been clobbered). Found running the real `sidick/micropython`
/// Amiga port (its own startup reads argv from `pr_Arguments`, not
/// A0/D0): left at 0/NULL, it always decided "no arguments" and fell
/// back to its REPL even when a script path was passed, regardless of
/// A0/D0 being correct -- confirmed by cross-checking against vamos,
/// which does set this field (`amitools`' `Process.init_args()`).
pub const PR_ARGUMENTS_OFFSET: u32 = 204;
/// `sizeof(struct Process)` per `<dos/dosextens.h>` -- `pr_CLI`'s own
/// offset (172) plus every field after it (`pr_ReturnAddr`/
/// `pr_PktWait`/`pr_WindowPtr`/`pr_HomeDir` 4 each = 16, `pr_Flags` 4,
/// `pr_ExitCode`/`pr_ExitData`/`pr_Arguments` 4 each = 12,
/// `pr_LocalVars` (`struct MinList`) 14, `pr_ShellPrivate` 4, `pr_CES`
/// 4) = 172 + 16 + 4 + 12 + 14 + 4 + 4 = 226... plus `pr_CLI` itself
/// (4) = 230. This runtime's fake current task is allocated at this
/// full size (not just [`TASK_STRUCT_SIZE`]) so real guest code that
/// treats it as a full `struct Process` -- as any libnix/SAS-C startup
/// does -- reads real, in-bounds (if mostly zeroed) memory rather than
/// running off the end of a bare `struct Task`-sized block.
pub const PROCESS_STRUCT_SIZE: u32 = 230;
/// `sizeof(struct CommandLineInterface)` per `<dos/dosextens.h>`: 16
/// fields, all 4 bytes each (`LONG`/`BPTR`/`BSTR`, every one
/// pointer-or-longword-sized) = 64.
pub(crate) const CLI_STRUCT_SIZE: u32 = 64;
/// `cli_SetName`: `BSTR`, offset 4 within `struct CommandLineInterface`
/// (after `cli_Result2`): the buffer holding the current directory's
/// name. Written by `crate::dosfile`'s `AllocDosObject(DOS_CLI)`, along
/// with the other three buffers below.
pub(crate) const CLI_SET_NAME_OFFSET: u32 = 4;
/// `cli_FailLevel`: `LONG`, offset 20 (`cli_CommandName` 16 + 4).
pub(crate) const CLI_FAIL_LEVEL_OFFSET: u32 = 20;
/// `cli_Prompt`: `BSTR`, offset 24 (`cli_FailLevel` 20 + 4).
pub(crate) const CLI_PROMPT_OFFSET: u32 = 24;
/// `cli_CommandFile`: `BSTR`, offset 36 (`cli_StandardInput` 28,
/// `cli_CurrentInput` 32, then this).
pub(crate) const CLI_COMMAND_FILE_OFFSET: u32 = 36;
/// `cli_Background`: `LONG`, offset 44 (`cli_CommandFile` 36,
/// `cli_Interactive` 40, then this).
pub(crate) const CLI_BACKGROUND_OFFSET: u32 = 44;
/// `cli_CommandName`: `BSTR`, offset 16 within `struct
/// CommandLineInterface` (`cli_Result2`/`cli_SetName`/`cli_CommandDir`/
/// `cli_ReturnCode` 4 each = 16, `cli_CommandName` is the 5th field).
/// Real `dos.library`'s `GetProgramName()` reads exactly this field
/// (see [`crate::dosfile::get_program_name_handler`]) -- found needed
/// running the real `AmiSnap` binary.
pub(crate) const CLI_COMMAND_NAME_OFFSET: u32 = 16;
/// `cli_StandardInput`: `BPTR`, offset 28 within `struct
/// CommandLineInterface` (`cli_Result2`/`cli_SetName`/`cli_CommandDir`/
/// `cli_ReturnCode`/`cli_CommandName`/`cli_FailLevel`/`cli_Prompt` 4
/// each = 28, `cli_StandardInput` is the 8th field). Real programs
/// (e.g. `C:Search`) read this directly -- not via `Input()` -- to
/// decide whether their input has been redirected, by comparing it
/// against `Input()`'s own return value and `IsInteractive()`. Found
/// via disassembling the real `Search` binary: leaving this at 0
/// (unset) makes it look, to any guest program that checks, as if
/// input was redirected from a non-interactive, non-`Input()` source
/// even on a plain unredirected CLI invocation.
pub(crate) const CLI_STANDARD_INPUT_OFFSET: u32 = 28;
/// `cli_CurrentInput`: `BPTR`, offset 32 (right after `cli_StandardInput`).
pub(crate) const CLI_CURRENT_INPUT_OFFSET: u32 = 32;
/// `cli_CurrentOutput`: `BPTR`, offset 48 (`cli_Background` 44, then this).
pub(crate) const CLI_CURRENT_OUTPUT_OFFSET: u32 = 48;
/// `cli_StandardOutput`: `BPTR`, offset 56 (`cli_DefaultStack` 52, then
/// this).
pub(crate) const CLI_STANDARD_OUTPUT_OFFSET: u32 = 56;
/// `pr_SegList`: `BPTR` to the process's segment array, offset 128
/// (`pr_Task` 92 + `pr_MsgPort` 34 + `pr_Pad` 2). Entry 3 holds the
/// running program's seglist; a Shell moves its own to entry 4.
pub(crate) const PR_SEGLIST_OFFSET: u32 = 128;
/// `cli_DefaultStack`: `LONG`, offset 52 within `struct
/// CommandLineInterface` (`cli_StandardInput` 28, `cli_CurrentInput` 4,
/// `cli_CommandFile` 4, `cli_Interactive` 4, `cli_Background` 4,
/// `cli_CurrentOutput` 4, summing to 48; `cli_DefaultStack` is the 14th
/// field). Per `<dos/dosextens.h>`: "stack size to use, in longwords";
/// real `NewCLI`/`RunCommand` fill it from the `Stack` shell command,
/// dividing bytes by 4. `ixemul.library`'s startup code
/// (`get_stack_size()` in `library/stackextend.c`) compares a
/// program's own `__stack` against `cli_DefaultStack * 4` to decide
/// whether to extend the stack -- left at 0 (unset), every program
/// looks stack-starved and ixemul always extends, using
/// [`PR_RETURNADDR_OFFSET`]'s (also-then-unset) bounds to decide where
/// the "current" frame is, with disastrous results (see that offset's
/// doc). Found needed running a real `ixemul.library` 80.1-linked
/// program (issue #178).
pub(crate) const CLI_DEFAULT_STACK_OFFSET: u32 = 52;

// --- struct StackSwapStruct field offsets (bytes from the struct's own
// address) -- per <exec/execbase.h>: `struct StackSwapStruct { APTR
// stk_Lower; ULONG stk_Upper; APTR stk_Pointer; };`. All three fields
// are plain 4-byte values, so the offsets are simply 0/4/8.

/// `stk_Lower`: `APTR`, offset 0.
const STK_LOWER: u32 = 0;
/// `stk_Upper`: `ULONG`, offset 4.
const STK_UPPER: u32 = 4;
/// `stk_Pointer`: `APTR`, offset 8.
const STK_POINTER: u32 = 8;

/// `NT_TASK` (1), per `<exec/nodes.h>`.
pub const NT_TASK: u8 = 1;
/// `NT_PROCESS` (13), per `<exec/nodes.h>`: the current task's type.
pub const NT_PROCESS: u8 = 13;

/// `SIGBREAKF_CTRL_C` (bit 12, `0x00001000`), per `<exec/exec.h>` --
/// what a real AmigaOS Shell maps a host Ctrl-C onto, and what
/// [`fold_pending_host_break`] folds a host `SIGINT`/`SIGTERM` into.
pub const SIGBREAKF_CTRL_C: u32 = 1 << 12;
/// `SIGBREAKF_CTRL_D`/`E`/`F` (bits 13-15), per `<exec/exec.h>`: what the
/// console raises for `Ctrl+D`/`E`/`F` in raw mode ([`crate::hostterm`]).
pub const SIGBREAKF_CTRL_D: u32 = 1 << 13;
pub const SIGBREAKF_CTRL_E: u32 = 1 << 14;
pub const SIGBREAKF_CTRL_F: u32 = 1 << 15;

/// Initial value of `tc_SigAlloc`: signal bits 0-15 are reserved for
/// system use and start out pre-allocated on a real kernel (`AllocSignal`
/// only ever hands out bits 16-31 to well-behaved callers, though this
/// module's `AllocSignal(-1)` search -- see [`alloc_signal_handler`] --
/// will fall through to a low bit too if every high one is exhausted,
/// same as real `AllocSignal` would).
pub const SIG_SYSTEM_RESERVED: u32 = 0x0000_FFFF;

/// Initial value of `tc_TrapAlloc`, and `ExecBase.TaskTrapAlloc`: `TRAP
/// #15` is reserved. On AmigaOS (an A4000 under amiberry),
/// `TaskTrapAlloc`, a CLI process, a `CreateNewProc` child and an
/// `AddTask` task built with 0 all have `0x8000`.
pub const TRAP_SYSTEM_RESERVED: u16 = 0x8000;

/// Fixed process name written to the fake current task's `ln_Name`.
/// This runtime doesn't model AmigaOS's real process-naming rules
/// (derived from the program's own filename); a constant, recognizable
/// name is enough for anything that just wants *a* name to print.
const PROCESS_NAME: &[u8] = b"volamos";

/// Set by the host `SIGINT`/`SIGTERM` handler (see
/// [`install_host_break_handler`]) when a host break has occurred but
/// hasn't yet been folded into any task's `tc_SigRecvd`. Only ever
/// written from a signal handler (`store`, async-signal-safe) or read
/// by [`fold_pending_host_break`] (`swap`); tests may also set it
/// directly to exercise the folding logic without raising a real
/// signal.
static PENDING_HOST_BREAK: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
unsafe extern "C" {
    /// The POSIX `signal(2)` function: installs `handler` for `signum`,
    /// returning the previous handler (ignored here). Declaring this
    /// prototype ourselves (rather than depending on the `libc` crate)
    /// adds no new dependency -- `libc` is linked by `std` on every
    /// platform this project targets anyway; this is just the minimal
    /// FFI surface needed to reach it.
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> extern "C" fn(i32);
    /// The POSIX `_exit(2)` function: terminates the process immediately,
    /// without running destructors, `atexit` hooks, or anything else --
    /// unlike [`std::process::exit`], this is async-signal-safe and so
    /// the only thing this module calls from within a signal handler.
    fn _exit(status: i32) -> !;
}

/// `SIGINT`, per POSIX (`<signal.h>`) -- the same numeric value on every
/// unix this project targets (Linux, macOS).
#[cfg(unix)]
const SIGINT: i32 = 2;
/// `SIGTERM`, per POSIX.
#[cfg(unix)]
const SIGTERM: i32 = 15;

/// The shell's usual exit code for a process terminated by `signum`
/// (`128 + signum`), used for this module's own forced-`_exit` paths --
/// see the module docs' "Polling granularity, and forced termination"
/// section.
#[cfg(unix)]
const fn signal_exit_code(signum: i32) -> i32 {
    128 + signum
}

/// The `SIGINT` handler: sets [`PENDING_HOST_BREAK`] so the next
/// dispatched library call delivers `SIGBREAKF_CTRL_C` to the guest --
/// unless it was *already* set (a prior `SIGINT` the guest hasn't
/// observed yet), in which case this is a second Ctrl-C and the guest
/// isn't cooperating, so terminate immediately instead. Both the atomic
/// swap and `_exit` are async-signal-safe; nothing else runs here.
#[cfg(unix)]
extern "C" fn handle_host_break(_signum: i32) {
    if PENDING_HOST_BREAK.swap(true, Ordering::SeqCst) {
        force_exit(SIGINT);
    }
}

/// Write end of the pipe a forced exit goes through (see [`force_exit`]),
/// or `-1` before [`install_host_break_handler`] has made it.
#[cfg(unix)]
static FORCE_EXIT_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Host directories to delete before a forced exit (the ephemeral `RAM:`/
/// `T:` backing directories): see [`register_exit_cleanup_dirs`].
static EXIT_CLEANUP_DIRS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Registers directories to remove if the process is forced to exit by a
/// host signal (a second Ctrl-C, or `SIGTERM`). A normal exit deletes
/// them itself, but the old forced path called `_exit` straight from the
/// signal handler and left `$TMPDIR/volamos-ram-*` behind -- which, with
/// `SA_RESTART` making a guest blocked in `recv`/`accept` ignore the
/// first Ctrl-C, was the usual way out (issue #363).
pub fn register_exit_cleanup_dirs(dirs: Vec<std::path::PathBuf>) {
    *EXIT_CLEANUP_DIRS.lock().unwrap_or_else(|e| e.into_inner()) = dirs;
}

/// The function [`register_exit_hook`] registered, if any.
type ExitHook = Box<dyn Fn(i32) + Send>;

static EXIT_HOOK: std::sync::Mutex<Option<ExitHook>> = std::sync::Mutex::new(None);

/// Registers a function to run just before the process is forced to exit
/// -- by a second Ctrl-C, `SIGTERM`, or `--timeout` ending a guest that
/// is blocked in a host call (see [`exit_now`]) -- with the exit status
/// about to be used. It runs on the ordinary thread that does the exit,
/// never in a signal handler, after the terminal is restored and the
/// directories of [`register_exit_cleanup_dirs`] are gone, so it may
/// allocate and write files. It does not run on a normal exit, where
/// `main` still has the run's own results (`--report-json`, issue #458).
pub fn register_exit_hook(hook: impl Fn(i32) + Send + 'static) {
    *EXIT_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
}

/// Runs the hook of [`register_exit_hook`] once. A lock another thread
/// holds is not waited for: a thread stuck on it must not keep the
/// process from ending.
fn run_exit_hook(code: i32) {
    let hook = match EXIT_HOOK.try_lock() {
        Ok(mut guard) => guard.take(),
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().take(),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    if let Some(hook) = hook {
        hook(code);
    }
}

/// Ends the process now with `code`, from an ordinary thread rather
/// than a signal handler: puts the terminal back, removes the
/// directories [`register_exit_cleanup_dirs`] registered, and exits
/// without unwinding the thread that is still running the guest. For
/// `--timeout` when the guest is blocked in a host call and so never
/// reaches the CPU's limit check (issue #453).
pub fn exit_now(code: i32) -> ! {
    crate::hostterm::restore_stdin_mode();
    let dirs = std::mem::take(&mut *EXIT_CLEANUP_DIRS.lock().unwrap_or_else(|e| e.into_inner()));
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
    run_exit_hook(code);
    #[cfg(unix)]
    unsafe {
        _exit(code)
    }
    #[cfg(not(unix))]
    std::process::exit(code)
}

/// Terminates the process because of `signum`. Called from a signal
/// handler, where only async-signal-safe calls are allowed -- deleting
/// directories is not -- so when the cleanup thread exists this just
/// writes the signal number to its pipe (`write(2)` is signal-safe) and
/// returns; the thread removes the registered directories and `_exit`s.
/// Without the thread (handlers never installed) it `_exit`s directly.
#[cfg(unix)]
fn force_exit(signum: i32) {
    let fd = FORCE_EXIT_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = signum as u8;
        let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        return;
    }
    unsafe { _exit(signal_exit_code(signum)) };
}

/// Starts the thread [`force_exit`] hands over to. Best effort: if the
/// pipe or thread can't be made, [`force_exit`] keeps its direct `_exit`.
#[cfg(unix)]
fn start_force_exit_thread() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let mut started_here = false;
    STARTED.call_once(|| started_here = true);
    if !started_here {
        return; // a second install must not leak a thread or swap the pipe
    }
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // Not inherited by `popen`/`System` children.
    for fd in [read_fd, write_fd] {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let spawned = std::thread::Builder::new()
        .name("volamos-force-exit".to_string())
        .spawn(move || {
            let mut byte = 0u8;
            let signum = loop {
                let n = unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) };
                if n == 1 {
                    break i32::from(byte);
                }
                if n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                break SIGTERM;
            };
            // A forced exit must not leave the user's terminal raw
            // (issue #315).
            crate::hostterm::restore_stdin_mode();
            let dirs =
                std::mem::take(&mut *EXIT_CLEANUP_DIRS.lock().unwrap_or_else(|e| e.into_inner()));
            for dir in dirs {
                let _ = std::fs::remove_dir_all(dir);
            }
            run_exit_hook(signal_exit_code(signum));
            unsafe { _exit(signal_exit_code(signum)) };
        });
    if spawned.is_ok() {
        FORCE_EXIT_FD.store(write_fd, Ordering::SeqCst);
    }
}

/// The `SIGTERM` handler: `SIGTERM` means "terminate", not "ask the
/// guest nicely" -- there is no cooperative delivery for it, so this
/// terminates the process immediately on every delivery. See the module
/// docs' "Polling granularity, and forced termination" section.
#[cfg(unix)]
extern "C" fn handle_host_term(_signum: i32) {
    force_exit(SIGTERM);
}

/// Installs the host `SIGINT`/`SIGTERM` handlers (see the module docs'
/// "Host `SIGINT`/`SIGTERM`" section). A no-op on any non-`unix` target.
///
/// Deliberately **not** called from [`crate::dispatch::Runtime::new`] --
/// installing process-wide signal handlers as a side effect of
/// constructing a `Runtime` would hijack the test runner's own `SIGINT`
/// handling for every unit test in this crate (including this module's
/// own). Callers that actually want host-break delivery (i.e.
/// `crates/volamos/src/main.rs`) call this explicitly, once, at startup.
pub fn install_host_break_handler() {
    #[cfg(unix)]
    start_force_exit_thread();
    #[cfg(unix)]
    unsafe {
        signal(SIGINT, handle_host_break);
        signal(SIGTERM, handle_host_term);
    }
}

/// Whether a host `SIGINT` is waiting to be folded into the guest
/// ([`PENDING_HOST_BREAK`]), without taking it. For a caller that is
/// itself waiting on the host with no guest running to deliver the break
/// to, where Ctrl-C can only mean "stop waiting".
pub fn host_break_pending() -> bool {
    PENDING_HOST_BREAK.load(Ordering::SeqCst)
}

/// Takes a pending host `SIGINT` without delivering it, and says whether
/// there was one: for a caller with no guest left to deliver it to.
pub fn take_pending_host_break() -> bool {
    PENDING_HOST_BREAK.swap(false, Ordering::SeqCst)
}

/// Puts back a host `SIGINT` that [`take_pending_host_break`] took, for
/// the guest to receive after all: for a caller that held it while the
/// guest was stopped.
pub fn put_back_host_break() {
    PENDING_HOST_BREAK.store(true, Ordering::SeqCst);
}

/// Atomically takes-and-clears [`PENDING_HOST_BREAK`]; if it was set,
/// ORs [`SIGBREAKF_CTRL_C`] into the *main* task's `tc_SigRecvd` and
/// wakes it if it is blocked in a `Wait` that includes the bit. Ctrl-C
/// belongs to the CLI process the user is typing at, not to whichever
/// `CreateNewProc` task happens to be running when the host signal is
/// noticed: delivered to the running task, a worker absorbed it and a
/// main task in `Wait(done | SIGBREAKF_CTRL_C)` was never interrupted
/// (issue #359). See the module docs' "Host `SIGINT`/`SIGTERM`" section
/// for when this is called and its polling-granularity limitation (the
/// woken main task still only runs at the next switch point, or when
/// the running task's quantum ends, see `crate::taskswitch`).
pub fn fold_pending_host_break<M: AddressSpace>(mem: &mut M, tasks: &mut TaskScheduler) {
    // `Ctrl+D`/`E`/`F` typed in raw mode (issue #315) travel with the
    // `SIGINT`: the same console, the same task, the same delivery points.
    crate::hostterm::pump_console_breaks();
    let mut breaks = crate::hostterm::take_console_breaks();
    if PENDING_HOST_BREAK.swap(false, Ordering::SeqCst) {
        breaks |= SIGBREAKF_CTRL_C;
    }
    if breaks != 0 {
        let main = tasks.main();
        let recvd = mem.read_u32(main + TC_SIGRECVD) | breaks;
        mem.write_u32(main + TC_SIGRECVD, recvd);
        if main != tasks.current() {
            tasks.wake_if_signal_matches(main, recvd);
        }
    }
}

/// Allocates and minimally initializes a fake "current task" `struct
/// Task` on the guest heap (see the module docs for exactly which
/// fields are set), returning its address. Called once from
/// [`crate::dispatch::Runtime::new`].
///
/// # Panics
///
/// Panics if the guest heap doesn't have room for the 92-byte struct
/// plus the process name string -- both allocations happen while the
/// heap is still essentially empty (this runs before the command-line
/// buffer is allocated), so this should never happen in practice; a
/// panic here is a clear, immediate signal of a misconfigured
/// (implausibly tiny) heap rather than a subtle downstream `NULL`
/// dereference.
///
/// `sp_lower`/`sp_upper` are this run's actual stack region bounds
/// (`[sp_lower, sp_upper)`, per [`crate::dispatch::Runtime::new`]'s
/// `StartConfig::stack_size`-derived layout), written into `tc_SPLower`/
/// `tc_SPUpper` (Phase 3 stage 6) so [`stack_swap_handler`] and
/// `Runtime::check_stack` have real bounds to work with from the start.
///
/// `input_addr`/`output_addr` are the guest addresses of the handles
/// `Input()`/`Output()` return, stored in `pr_CIS`/`pr_COS` as BPTRs.
///
/// `return_addr_footer` is the guest address of the reserved-stack-size
/// longword in the entry frame [`crate::dispatch::Runtime::new`]
/// already wrote at the top of the stack region, one longword above
/// the initial `sp` (per [`PR_RETURNADDR_OFFSET`]'s doc), written here
/// into `pr_ReturnAddr` unchanged; `cli_DefaultStack` (see
/// [`CLI_DEFAULT_STACK_OFFSET`]) is derived from the same `[sp_lower,
/// sp_upper)` region as `tc_SPLower`/`tc_SPUpper` below, so both
/// fields describe one consistent reserved-stack size.
#[allow(clippy::too_many_arguments)] // internal setup helper; one param per real struct field it fills
pub fn create_current_task<M: AddressSpace>(
    mem: &mut M,
    heap: &mut GuestHeap,
    sp_lower: u32,
    sp_upper: u32,
    program_name: &str,
    input_addr: u32,
    output_addr: u32,
    return_addr_footer: u32,
) -> u32 {
    let task = heap
        .alloc(&mut *mem, PROCESS_STRUCT_SIZE)
        .expect("guest heap has room for the fake current task struct");

    // Zero the whole struct first -- every field this module doesn't
    // maintain (tc_Flags, tc_State, tc_IDNestCnt, tc_TDNestCnt, and
    // everything past tc_SPUpper, plus every pr_* field beyond
    // pr_MsgPort/pr_CLI) stays zeroed, matching a freshly allocated
    // block; nothing in this runtime reads those fields. tc_SPLower/
    // tc_SPUpper/pr_MsgPort/pr_CLI are overwritten with real values
    // below.
    for i in 0..PROCESS_STRUCT_SIZE {
        mem.write_u8(task.wrapping_add(i), 0);
    }

    // tc_Node: ln_Type = NT_PROCESS, ln_Name -> a heap-allocated process
    // name string. ln_Succ/ln_Pred/ln_Pri stay 0 -- this fake task is
    // never linked onto any exec task list (there is no such list
    // here).
    mem.write_u8(task + LN_TYPE, NT_PROCESS);
    let name_addr = heap
        .alloc(&mut *mem, PROCESS_NAME.len() as u32 + 1)
        .expect("guest heap has room for the process name string");
    write_c_string(mem, name_addr, PROCESS_NAME);
    mem.write_u32(task + LN_NAME, name_addr);

    // tc_SigAlloc: the 16 system-reserved low signal bits start
    // pre-allocated, matching real AmigaOS's initial state; so is TRAP
    // #15 in tc_TrapAlloc.
    mem.write_u32(task + TC_SIGALLOC, SIG_SYSTEM_RESERVED);
    mem.write_u16(task + TC_TRAPALLOC, TRAP_SYSTEM_RESERVED);
    // exec's TaskTrapCode, which a program may have replaced
    let trap_code = mem.read_u32(
        crate::dispatch::EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_TASKTRAPCODE_OFFSET,
    );
    mem.write_u32(task + TC_TRAPCODE, trap_code);

    // tc_SPLower/tc_SPUpper: this run's actual stack region bounds (see
    // this function's doc).
    mem.write_u32(task + TC_SPLOWER, sp_lower);
    mem.write_u32(task + TC_SPUPPER, sp_upper);

    // pr_ReturnAddr: see PR_RETURNADDR_OFFSET's doc and this
    // function's own doc for `return_addr_footer`.
    mem.write_u32(task + PR_RETURNADDR_OFFSET, return_addr_footer);

    // pr_MsgPort: a real, valid (if perpetually empty) MsgPort owned by
    // this task -- see PR_MSGPORT_OFFSET's doc.
    init_msg_port_fields(mem, task + PR_MSGPORT_OFFSET, task);

    // pr_CIS/pr_COS: the same handles Input()/Output() return;
    // pr_ConsoleTask: the handler port those handles name.
    mem.write_u32(task + PR_CIS_OFFSET, bptr_from_addr(input_addr));
    mem.write_u32(task + PR_COS_OFFSET, bptr_from_addr(output_addr));
    let console_port = mem.read_u32(output_addr + crate::dosfile::FH_TYPE_OFFSET);
    mem.write_u32(task + PR_CONSOLE_TASK_OFFSET, console_port);

    // pr_CLI: a real, heap-allocated (if otherwise empty) struct
    // CommandLineInterface, written as a BPTR -- see PR_CLI_OFFSET's doc
    // for why this must be non-NULL.
    let cli_addr = heap
        .alloc(&mut *mem, CLI_STRUCT_SIZE)
        .expect("guest heap has room for the fake CLI struct");
    for i in 0..CLI_STRUCT_SIZE {
        mem.write_u8(cli_addr.wrapping_add(i), 0);
    }
    mem.write_u32(task + PR_CLI_OFFSET, bptr_from_addr(cli_addr));

    // cli_CommandName: a real BSTR with the guest program's own name
    // (an empty BSTR if the caller didn't supply one -- see
    // CLI_COMMAND_NAME_OFFSET's doc), so GetProgramName() has real
    // data to read instead of NUL/zero bytes. The buffer has room for a
    // full 255-byte name and the NUL after it (the Shell's and
    // AllocDosObject(DOS_CLI)'s do too), because startup code writes into it: vbcc's startup NUL-terminates
    // the name in place (`clrb (a0,d0.l)`, found by stepping ACE 3.0.1
    // through --gdbserver), and a buffer of exactly 1 + len bytes let that
    // NUL land on the first byte of the command line allocated next, so
    // the program saw no arguments.
    let name_bytes = program_name.as_bytes();
    let cli_command_name_addr = heap
        .alloc(&mut *mem, crate::dosfile::CLI_BUFFER_DEFAULT + 2)
        .expect("guest heap has room for the fake cli_CommandName BSTR");
    for i in 0..crate::dosfile::CLI_BUFFER_DEFAULT + 2 {
        mem.write_u8(cli_command_name_addr.wrapping_add(i), 0);
    }
    write_bstr(mem, cli_command_name_addr, name_bytes);
    mem.write_u32(
        cli_addr + CLI_COMMAND_NAME_OFFSET,
        bptr_from_addr(cli_command_name_addr),
    );

    // cli_StandardInput: the same handle this process's own Input()
    // returns -- see CLI_STANDARD_INPUT_OFFSET's doc.
    mem.write_u32(
        cli_addr + CLI_STANDARD_INPUT_OFFSET,
        bptr_from_addr(input_addr),
    );

    // cli_DefaultStack: this run's reserved stack size, in longwords
    // -- see CLI_DEFAULT_STACK_OFFSET's doc.
    mem.write_u32(
        cli_addr + CLI_DEFAULT_STACK_OFFSET,
        (sp_upper - sp_lower) / 4,
    );

    task
}

/// `TAG_USER`, per `<utility/tagitem.h>`.
const TAG_USER: u32 = 0x8000_0000;
/// `NP_Dummy`, per `<dos/dostags.h>`: `TAG_USER + 1000`. Every other
/// `NP_*` tag is defined relative to this.
const NP_DUMMY: u32 = TAG_USER + 1000;
/// `NP_Seglist` (`NP_Dummy + 1`, `BPTR`): a seglist from `LoadSeg`, whose
/// first segment's code is the child's entry point. The other, mutually
/// exclusive, way to say what to run -- see [`NP_ENTRY`].
const NP_SEGLIST: u32 = NP_DUMMY + 1;
/// `NP_FreeSeglist` (`NP_Dummy + 2`, `BOOL`): `UnLoadSeg` the
/// `NP_Seglist` when the process ends. Default **FALSE**: `dostags.i`
/// and the V40 autodoc say TRUE, but the NDK 3.2 `CreateNewProc`
/// autodoc's BUGS section states it "was erraneously documented to have
/// the default TRUE, but the default was always FALSE" (`dostags.h` has
/// FALSE too).
const NP_FREESEGLIST: u32 = NP_DUMMY + 2;
/// `NP_Entry` (`NP_Dummy + 3`): the child task's entry point. One of this
/// and [`NP_SEGLIST`] is required.
const NP_ENTRY: u32 = NP_DUMMY + 3;
/// `NP_Input` (`NP_Dummy + 4`): `pr_CIS`, stored as given. Default: a
/// new `NIL:` handle.
const NP_INPUT: u32 = NP_DUMMY + 4;
/// `NP_Output` (`NP_Dummy + 5`): `pr_COS`, as `NP_Input`.
const NP_OUTPUT: u32 = NP_DUMMY + 5;
/// `NP_CloseInput` (`NP_Dummy + 6`): close `pr_CIS` at exit. Default
/// TRUE.
const NP_CLOSEINPUT: u32 = NP_DUMMY + 6;
/// `NP_CloseOutput` (`NP_Dummy + 7`): close `pr_COS` at exit. Default
/// TRUE.
const NP_CLOSEOUTPUT: u32 = NP_DUMMY + 7;
/// `NP_Error` (`NP_Dummy + 8`): `pr_CES`. Default `0`.
const NP_ERROR: u32 = NP_DUMMY + 8;
/// `NP_CloseError` (`NP_Dummy + 9`): close `pr_CES` at exit. Default
/// FALSE.
const NP_CLOSEERROR: u32 = NP_DUMMY + 9;
/// `NP_CurrentDir` (`NP_Dummy + 10`, `BPTR`): the new process's current
/// directory, used as given; `0` means none. Default: a `DupLock` of the
/// caller's.
const NP_CURRENTDIR: u32 = NP_DUMMY + 10;
/// `NP_StackSize` (`NP_Dummy + 11`): stack size in bytes.
const NP_STACKSIZE: u32 = NP_DUMMY + 11;
/// `NP_HomeDir` (`NP_Dummy + 16`, `BPTR`): the new process's home
/// directory, used as given; `0` means none. Default: a `DupLock` of the
/// caller's.
const NP_HOMEDIR: u32 = NP_DUMMY + 16;
/// `NP_CopyVars` (`NP_Dummy + 17`, `BOOL`): copy the caller's local
/// shell variables to the new process. Default TRUE.
pub(crate) const NP_COPYVARS: u32 = NP_DUMMY + 17;
/// `NP_Name` (`NP_Dummy + 12`): process name, a plain NUL-terminated C
/// string per the autodoc (not a `BSTR`).
const NP_NAME: u32 = NP_DUMMY + 12;
/// `NP_Priority` (`NP_Dummy + 13`).
const NP_PRIORITY: u32 = NP_DUMMY + 13;
/// `NP_ConsoleTask` (`NP_Dummy + 14`): `pr_ConsoleTask`. Default: the
/// parent's.
const NP_CONSOLETASK: u32 = NP_DUMMY + 14;
/// `NP_WindowPtr` (`NP_Dummy + 15`): `pr_WindowPtr`. Default: the
/// parent's.
const NP_WINDOWPTR: u32 = NP_DUMMY + 15;
/// `NP_ExitCode` (`NP_Dummy + 24`): code to call as the process ends.
pub(crate) const NP_EXITCODE: u32 = NP_DUMMY + 24;
/// `NP_ExitData` (`NP_Dummy + 25`): its argument, passed in `D1`.
pub(crate) const NP_EXITDATA: u32 = NP_DUMMY + 25;
/// `NP_Arguments` (`NP_Dummy + 21`): a C string, copied, that the entry
/// point gets in `A0` with its length in `D0`, and `pr_Arguments`.
const NP_ARGUMENTS: u32 = NP_DUMMY + 21;
/// `NP_Cli` (`NP_Dummy + 18`, `BOOL`): give the new process a
/// `struct CommandLineInterface` of its own. Default FALSE.
const NP_CLI: u32 = NP_DUMMY + 18;
/// `NP_Path` (`NP_Dummy + 19`, `BPTR`): the new CLI's command path, a
/// chain of `{BPTR next; BPTR lock}` nodes the process owns. Only with
/// `NP_Cli`; default a copy of the caller's.
const NP_PATH: u32 = NP_DUMMY + 19;
/// `NP_CommandName` (`NP_Dummy + 20`): the new CLI's command name, a C
/// string (not a `BSTR`). Only with `NP_Cli`; default the caller's.
const NP_COMMANDNAME: u32 = NP_DUMMY + 20;

/// Real `CreateNewProc`'s documented default `NP_StackSize`: 4000
/// bytes.
const DEFAULT_NP_STACKSIZE: u32 = 4000;
/// Real `CreateNewProc`'s documented default `NP_Name`.
const DEFAULT_NP_NAME: &str = "New Process";

/// Builds a minimal `struct Process`/`struct Task` for a
/// `dos.library/CreateNewProc` child task (issue #121) -- the same
/// struct-`Process` layout [`create_current_task`] builds for the main
/// task, but *not* its CLI-process fields: `pr_CLI` stays `NULL`.
/// [`create_new_proc_handler`] fills in the standard handles,
/// `pr_ConsoleTask` and `pr_WindowPtr` from its tags.
///
/// Returns `None` (rather than panicking, unlike [`create_current_task`]
/// -- which only ever runs once, at [`crate::dispatch::Runtime::new`]
/// time, when the heap is essentially empty) if the guest heap has no
/// room: `CreateNewProc` can be called at any point in a long-running
/// guest program, so running out of heap here is a real, expected
/// failure mode its caller needs to turn into a `NULL` result, not a
/// host panic.
fn create_task<M: AddressSpace>(
    mem: &mut M,
    heap: &mut GuestHeap,
    name: &str,
    priority: i8,
    sp_lower: u32,
    sp_upper: u32,
) -> Option<u32> {
    let task = heap.alloc(mem, PROCESS_STRUCT_SIZE).ok()?;
    for i in 0..PROCESS_STRUCT_SIZE {
        mem.write_u8(task.wrapping_add(i), 0);
    }
    mem.write_u8(task + LN_TYPE, NT_PROCESS);
    mem.write_u8(task + crate::execlist::LN_PRI, priority as u8);

    let name_bytes = name.as_bytes();
    let name_addr = heap.alloc(mem, name_bytes.len() as u32 + 1).ok()?;
    write_c_string(mem, name_addr, name_bytes);
    mem.write_u32(task + LN_NAME, name_addr);

    mem.write_u32(task + TC_SIGALLOC, SIG_SYSTEM_RESERVED);
    mem.write_u16(task + TC_TRAPALLOC, TRAP_SYSTEM_RESERVED);
    // exec's TaskTrapCode, which a program may have replaced
    let trap_code = mem.read_u32(
        crate::dispatch::EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_TASKTRAPCODE_OFFSET,
    );
    mem.write_u32(task + TC_TRAPCODE, trap_code);
    mem.write_u32(task + TC_SPLOWER, sp_lower);
    mem.write_u32(task + TC_SPUPPER, sp_upper);
    init_msg_port_fields(mem, task + PR_MSGPORT_OFFSET, task);
    give_process_port_a_signal(mem, task);

    Some(task)
}

/// Gives a new process's `pr_MsgPort` a real signal bit (the highest free
/// one, as `AllocSignal(-1)` picks; which bit real dos.library picks is not
/// verified, and nothing but "a bit a `PutMsg` can raise" is relied on):
/// a process that waits on its own port, as ARI's `ahi.device` puller does
/// (`1 << pr_MsgPort.mp_SigBit` in its `Wait`, a `PutMsg` to
/// `&process->pr_MsgPort` from its opener), needs a bit that a `PutMsg` can
/// signal. Left as the placeholder if no bit is free.
fn give_process_port_a_signal<M: AddressSpace>(mem: &mut M, task: u32) {
    let alloc = mem.read_u32(task + TC_SIGALLOC);
    if let Some(bit) = (0..32u32).rev().find(|&bit| alloc & (1 << bit) == 0) {
        mem.write_u32(task + TC_SIGALLOC, alloc | (1 << bit));
        mem.write_u8(
            task + PR_MSGPORT_OFFSET + crate::execlist::MP_SIGBIT,
            bit as u8,
        );
    }
}

/// The `ti_Data` of tag `id` in the tag list at `tags`, if it is there.
pub(crate) fn tag_data<M: AddressSpace>(mem: &M, tags: u32, id: u32) -> Option<u32> {
    let item = crate::utility::find_tag_item_impl(mem, id, tags);
    (item != 0).then(|| mem.read_u32(item + 4))
}

/// A new `NIL:` handle's `BPTR` for a child's standard handle, or `0`.
fn open_nil<C: Cpu>(ctx: &mut HandlerContext<'_, C>, mode: i32) -> u32 {
    ctx.dos.open(ctx.heap, ctx.mem, "NIL:", mode).unwrap_or(0)
}

/// `dos.library`'s `CreateNewProc` (LVO -498: `D1` = tag list). `D0` =
/// the new `struct Process*`, or `NULL` on failure -- see issue #121
/// and `crate::taskswitch`'s module doc for the scheduling this plugs
/// a new task into.
///
/// Scope: `NP_Entry` or `NP_Seglist` (one is required), `NP_StackSize`, `NP_Name`,
/// `NP_Priority`, the standard handles (`NP_Input`/`NP_Output`/
/// `NP_Error` and their `NP_Close*` flags, which [`task_exit_stub_handler`]
/// acts on), `NP_ConsoleTask`, `NP_WindowPtr`, `NP_Arguments` and
/// `NP_ExitCode`/`NP_ExitData` (see [`task_exit_stub_handler`]), with
/// the defaults `<dos/dostags.h>` documents. The handles are stored as
/// given, unchecked, as real DOS does: libpthread passes a thread's
/// slot number in `NP_Input` and reads it back from `pr_CIS`.
/// `NP_CurrentDir`/`NP_HomeDir` are not read, since this runtime has
/// one current directory for the whole run, not one per process.
/// `NP_Seglist` (issue #346) -- the other, mutually exclusive way real
/// `CreateNewProc` accepts what to run -- takes a seglist from `LoadSeg`
/// instead of a bare function pointer, as Workbench and `WBRun`-style
/// launchers do. The child starts at the first segment's code (the
/// `BPTR`'s address plus 4, as [`crate::dosseg`]'s `RunCommand` computes
/// it). It must be a live seglist: anything else is a guest bug that
/// would jump into garbage, so it fails the run naming the call, as
/// `UnLoadSeg` does. `NP_FreeSeglist` (default FALSE, see
/// [`NP_FREESEGLIST`]) makes the process `UnLoadSeg` it when it ends; on
/// failure the caller keeps ownership, and a seglist the guest already
/// unloaded fails the run at exit rather than panicking. Giving both
/// `NP_Seglist` and `NP_Entry` is documented as invalid; `NP_Seglist`
/// wins here, and that choice is not hardware-checked. `NP_Cli` (issue
/// #568) gives the process a `struct CommandLineInterface`: see
/// [`spawn_process`] for what it holds, and what the process then is to
/// startup code (a CLI process, not one waiting for a Workbench
/// message). `NP_CommandName` names it (a C string; default the caller's
/// `cli_CommandName`), and `NP_Path` is its command path, used as given
/// and freed when the process ends (default: the caller's, `DupLock`ed
/// directory by directory, and none if the caller has no CLI) -- the
/// NDK 3.2 `CreateNewProc` autodoc for all three, and AROS's
/// `rom/dos/createnewproc.c` for the order. The remaining tags
/// (`NP_NotifyOnDeath`/`NP_Synchronous`, which real DOS never
/// implemented) are ignored.
///
/// The child's initial registers: `A7` = the top of its own freshly
/// allocated stack (with [`crate::dispatch::TASK_EXIT_STUB_ADDR`]
/// pre-pushed as the return address for its outermost `rts`, exactly
/// the way [`crate::dispatch::Runtime::new`] pre-pushes `EXIT_STUB_ADDR`
/// for the main task's own outermost `rts`), `PC` = `NP_Entry`, `A0`/`D0`
/// = the `NP_Arguments` copy and its length (`0`/`0` without one), every
/// other register zeroed.
fn create_new_proc_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let tags = ctx.cpu.data_register(DataRegister(1));

    let seglist = tag_data(ctx.mem, tags, NP_SEGLIST).filter(|&seg| seg != 0);
    let (entry, seglist_to_free) = match seglist {
        Some(seg) => {
            let Some(first_segment) = ctx
                .dos
                .seglists
                .get(&seg)
                .and_then(|alloc_addrs| alloc_addrs.first().copied())
            else {
                return Err(DispatchError::HandlerFailed {
                    library: "dos.library".to_string(),
                    lvo: -498,
                    handler_name: "CreateNewProc".to_string(),
                    message: format!(
                        "NP_Seglist {seg:#x} is not a seglist returned by LoadSeg (or it \
                         has been unloaded)"
                    ),
                });
            };
            let entry = first_segment.wrapping_add(crate::dosseg::SEG_HEADER_SIZE);
            let free = tag_data(ctx.mem, tags, NP_FREESEGLIST).is_some_and(|v| v != 0);
            (entry, if free { seg } else { 0 })
        }
        None => match tag_data(ctx.mem, tags, NP_ENTRY) {
            Some(entry) => (entry, 0),
            None => {
                return Err(DispatchError::HandlerFailed {
                    library: "dos.library".to_string(),
                    lvo: -498,
                    handler_name: "CreateNewProc".to_string(),
                    message: "one of NP_Entry or NP_Seglist is required".to_string(),
                });
            }
        },
    };

    let stack_size = tag_data(ctx.mem, tags, NP_STACKSIZE).unwrap_or(DEFAULT_NP_STACKSIZE);

    let name = match tag_data(ctx.mem, tags, NP_NAME) {
        Some(ptr) => {
            String::from_utf8_lossy(&crate::guestmem::read_c_string(ctx.mem, ptr)).into_owned()
        }
        None => DEFAULT_NP_NAME.to_string(),
    };

    let priority = match tag_data(ctx.mem, tags, NP_PRIORITY) {
        Some(pri) => pri as i8,
        None => ctx
            .mem
            .read_u8(ctx.current_task.wrapping_add(crate::execlist::LN_PRI)) as i8,
    };

    // NP_Arguments: copied, as real DOS does, and then the caller's own
    // string may go away.
    let args = match tag_data(ctx.mem, tags, NP_ARGUMENTS) {
        Some(ptr) if ptr != 0 => Some(crate::guestmem::read_c_string(ctx.mem, ptr)),
        _ => None,
    };

    let mut flags = 0;
    if tag_data(ctx.mem, tags, NP_CLOSEINPUT).is_none_or(|v| v != 0) {
        flags |= PRF_CLOSEINPUT;
    }
    if tag_data(ctx.mem, tags, NP_CLOSEOUTPUT).is_none_or(|v| v != 0) {
        flags |= PRF_CLOSEOUTPUT;
    }
    if tag_data(ctx.mem, tags, NP_CLOSEERROR).is_some_and(|v| v != 0) {
        flags |= PRF_CLOSEERROR;
    }

    let cli = tag_data(ctx.mem, tags, NP_CLI).is_some_and(|v| v != 0);
    let cli_command_name = cli.then(|| match tag_data(ctx.mem, tags, NP_COMMANDNAME) {
        Some(ptr) if ptr != 0 => {
            String::from_utf8_lossy(&crate::guestmem::read_c_string(ctx.mem, ptr)).into_owned()
        }
        _ => caller_command_name(ctx.mem, ctx.current_task),
    });
    let command_path = tag_data(ctx.mem, tags, NP_PATH);

    let spec = SpawnSpec {
        entry,
        stack_size,
        name,
        priority,
        args,
        input: tag_data(ctx.mem, tags, NP_INPUT),
        output: tag_data(ctx.mem, tags, NP_OUTPUT),
        error: tag_data(ctx.mem, tags, NP_ERROR).unwrap_or(0),
        flags,
        console: tag_data(ctx.mem, tags, NP_CONSOLETASK),
        window: tag_data(ctx.mem, tags, NP_WINDOWPTR),
        exit_code: tag_data(ctx.mem, tags, NP_EXITCODE).unwrap_or(0),
        exit_data: tag_data(ctx.mem, tags, NP_EXITDATA).unwrap_or(0),
        current_dir: tag_data(ctx.mem, tags, NP_CURRENTDIR),
        home_dir: tag_data(ctx.mem, tags, NP_HOMEDIR),
        copy_vars: tag_data(ctx.mem, tags, NP_COPYVARS).is_none_or(|v| v != 0),
        cli_command_name,
        seglist: seglist_to_free,
    };
    let task = spawn_process(ctx, spec).unwrap_or(0);
    // `spawn_process` gave the child its CLI, for the name `cli_command_name`
    // carries: there is one whenever there is a child.
    let child_cli = (task != 0)
        .then(|| crate::guestmem::addr_from_bptr(ctx.mem.read_u32(task + PR_CLI_OFFSET)))
        .filter(|&addr| addr != 0);
    if let Some(child_cli) = child_cli.filter(|_| cli) {
        match command_path {
            // Used as given, and the child's to free: the NDK 3.2 autodoc
            // says only a default path is copied.
            Some(list) => ctx.mem.write_u32(child_cli + CLI_COMMAND_DIR_OFFSET, list),
            None => {
                // A copy of the caller's: a lock on each directory it names.
                // `seed_command_dirs` leaves the list `refresh_command_dirs`
                // read in `command_dirs`, which is the caller's own.
                ctx.dos.refresh_command_dirs(ctx.mem, ctx.current_task);
                let dirs = ctx.dos.command_dirs.clone();
                ctx.dos.seed_command_dirs(ctx.heap, ctx.mem, task, &dirs);
                ctx.dos.command_dirs = dirs;
            }
        }
    }
    ctx.cpu.set_data_register(DataRegister(0), task);
    Ok(())
}

/// The address of `task`'s `struct CommandLineInterface`, or `0`: a task
/// that is not a `Process` (one made with `AddTask`) has no `pr_CLI` to
/// read, and the bytes at that offset of its shorter `struct Task` are
/// someone else's.
fn process_cli(mem: &dyn AddressSpace, task: u32) -> u32 {
    if mem.read_u8(task + LN_TYPE) != NT_PROCESS {
        return 0;
    }
    crate::guestmem::addr_from_bptr(mem.read_u32(task + PR_CLI_OFFSET))
}

/// `cli_CommandName` of `task`'s CLI, which `NP_Cli`'s `NP_CommandName`
/// defaults to; empty if it has no CLI.
fn caller_command_name(mem: &dyn AddressSpace, task: u32) -> String {
    let cli = process_cli(mem, task);
    if cli == 0 {
        return String::new();
    }
    let name = crate::guestmem::addr_from_bptr(mem.read_u32(cli + CLI_COMMAND_NAME_OFFSET));
    if name == 0 {
        return String::new();
    }
    String::from_utf8_lossy(&crate::guestmem::read_bstr(mem, name)).into_owned()
}

/// What [`spawn_process`] needs to start a process: everything
/// `CreateNewProc`'s tags can say, resolved to values, plus what only
/// `SystemTagList` needs.
pub(crate) struct SpawnSpec {
    pub entry: u32,
    pub stack_size: u32,
    pub name: String,
    pub priority: i8,
    /// `NP_Arguments`: the bytes DOS copies and hands the entry in
    /// `A0`/`D0`. `None` means none (`A0`/`D0` = 0).
    pub args: Option<Vec<u8>>,
    /// The standard handles, as BPTRs; `None` for input/output means a
    /// `NIL:` of the child's own.
    pub input: Option<u32>,
    pub output: Option<u32>,
    pub error: u32,
    /// `pr_Flags`' `PRF_CLOSE*` bits.
    pub flags: u32,
    /// `None` inherits the parent's.
    pub console: Option<u32>,
    pub window: Option<u32>,
    /// `NP_ExitCode`/`NP_ExitData`; `0` for no exit routine.
    pub exit_code: u32,
    pub exit_data: u32,
    /// `NP_CurrentDir` (a lock BPTR used as given); `None` is a `DupLock`
    /// of the caller's current directory.
    pub current_dir: Option<u32>,
    /// `NP_HomeDir`, as `current_dir`.
    pub home_dir: Option<u32>,
    /// `NP_CopyVars`: start with a copy of the caller's local variables.
    pub copy_vars: bool,
    /// `Some(name)` gives the process a real `CommandLineInterface`
    /// whose `cli_CommandName` is `name`, as a process started by a shell
    /// has -- startup code treats a process without one as launched from
    /// Workbench and waits for a `WBStartup` message that never comes.
    pub cli_command_name: Option<String>,
    /// A seglist (from `LoadSeg`) holding the code at `entry`, to
    /// `UnLoadSeg` when the process ends; `0` for none.
    pub seglist: u32,
}

/// Creates a process from `spec` and makes it ready to run (it doesn't
/// run until some later switch point picks it, as `CreateNewProc` never
/// yields). Returns its `struct Process*`, or `None` if the guest heap
/// has no room.
///
/// The child's initial registers: `A7` = the top of its own freshly
/// allocated stack, below the `pr_ReturnAddr` entry frame (with
/// [`crate::dispatch::TASK_EXIT_STUB_ADDR`] as the return address for
/// its outermost `rts`, exactly the way
/// [`crate::dispatch::Runtime::new`] builds the same frame with
/// `EXIT_STUB_ADDR` for the main task), `PC` = `entry`, `A0`/`D0`
/// = the argument copy and its length (`0`/`0` without one), every
/// other register zeroed.
pub(crate) fn spawn_process<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    spec: SpawnSpec,
) -> Option<u32> {
    let stack_size = spec.stack_size.max(crate::guestmem::MIN_STACK_SIZE);

    let (args, args_len) = match &spec.args {
        Some(bytes) => {
            let copy = ctx.heap.alloc(ctx.mem, bytes.len() as u32 + 1).ok()?;
            write_c_string(ctx.mem, copy, bytes);
            (copy, bytes.len() as u32)
        }
        None => (0, 0),
    };

    let stack_block = ctx.heap.alloc(ctx.mem, stack_size).ok()?;
    let sp_upper = stack_block.wrapping_add(stack_size) & !3;
    // The child's entry frame, in the same `RunCommand`/`CallEntry`
    // layout `Runtime::new` builds for the main task (see
    // [`PR_RETURNADDR_OFFSET`]'s doc): the caller's-stack-pointer slot
    // (`0` -- the child's outermost `rts` lands on the task exit stub,
    // there is no guest-side caller), then the reserved stack size
    // with `pr_ReturnAddr` pointing at it, then the return address at
    // the child's initial `sp`, one longword below. Startup code that
    // keys off `pr_ReturnAddr` -- vbcc's `minres.o`, ixemul's stack
    // extension -- needs this on a `CreateNewProc` child exactly as
    // much as on the main task (issue #279).
    ctx.mem.write_u32(sp_upper.wrapping_sub(4), 0);
    let return_addr_footer = sp_upper.wrapping_sub(8);
    ctx.mem
        .write_u32(return_addr_footer, return_addr_footer - stack_block);
    let sp = return_addr_footer.wrapping_sub(4);
    ctx.mem.write_u32(sp, crate::dispatch::TASK_EXIT_STUB_ADDR);

    let task = create_task(
        ctx.mem,
        ctx.heap,
        &spec.name,
        spec.priority,
        stack_block,
        sp_upper,
    )?;

    let input = match spec.input {
        Some(bptr) => bptr,
        None => open_nil(ctx, crate::dosfile::MODE_OLDFILE),
    };
    let output = match spec.output {
        Some(bptr) => bptr,
        None => open_nil(ctx, crate::dosfile::MODE_NEWFILE),
    };
    let parent = ctx.current_task;
    let console = spec
        .console
        .unwrap_or_else(|| ctx.mem.read_u32(parent + PR_CONSOLE_TASK_OFFSET));
    let window = spec
        .window
        .unwrap_or_else(|| ctx.mem.read_u32(parent + PR_WINDOW_PTR_OFFSET));
    ctx.mem.write_u32(task + PR_CIS_OFFSET, input);
    ctx.mem.write_u32(task + PR_COS_OFFSET, output);
    ctx.mem.write_u32(task + PR_CES_OFFSET, spec.error);
    ctx.mem.write_u32(task + PR_FLAGS_OFFSET, spec.flags);
    ctx.mem.write_u32(task + PR_CONSOLE_TASK_OFFSET, console);
    ctx.mem.write_u32(task + PR_WINDOW_PTR_OFFSET, window);
    ctx.mem.write_u32(task + PR_ARGUMENTS_OFFSET, args);
    ctx.mem
        .write_u32(task + PR_RETURNADDR_OFFSET, return_addr_footer);
    ctx.mem.write_u32(task + PR_EXITCODE_OFFSET, spec.exit_code);
    ctx.mem.write_u32(task + PR_EXITDATA_OFFSET, spec.exit_data);
    if let Some(command_name) = &spec.cli_command_name {
        let cli = ctx.heap.alloc(ctx.mem, CLI_STRUCT_SIZE).ok()?;
        for i in 0..CLI_STRUCT_SIZE {
            ctx.mem.write_u8(cli.wrapping_add(i), 0);
        }
        // The four `BSTR` buffers `AllocDosObject(DOS_CLI)` makes, which
        // `CreateNewProc` takes its CLI from (AROS `createnewproc.c`): empty
        // but for the command name, with room for 255 bytes, so
        // `SetProgramName`, `SetPrompt` and `SetCurrentDirName` have
        // somewhere to write. A startup that wants them (libnix's
        // `posix_spawn()` child reads and writes the CLI) finds them there.
        let mut buffers = [0u32; 4];
        for n in 0..buffers.len() {
            let Ok(block) = ctx
                .heap
                .alloc(ctx.mem, crate::dosfile::CLI_BUFFER_DEFAULT + 1)
            else {
                // The heap is full: give back what the CLI took.
                for done in &buffers[..n] {
                    let _ = ctx.heap.free(*done);
                }
                let _ = ctx.heap.free(cli);
                return None;
            };
            for i in 0..=crate::dosfile::CLI_BUFFER_DEFAULT {
                ctx.mem.write_u8(block.wrapping_add(i), 0);
            }
            buffers[n] = block;
        }
        let [set_name, command_name_bstr, command_file, prompt] = buffers;
        write_bstr(ctx.mem, command_name_bstr, command_name.as_bytes());
        // The prompt starts as the caller's (AROS does the same), so a
        // command run from a shell shows the shell's.
        let caller_cli = process_cli(ctx.mem, parent);
        if caller_cli != 0 {
            let caller_prompt =
                crate::guestmem::addr_from_bptr(ctx.mem.read_u32(caller_cli + CLI_PROMPT_OFFSET));
            if caller_prompt != 0 {
                let text = crate::guestmem::read_bstr(ctx.mem, caller_prompt);
                write_bstr(ctx.mem, prompt, &text);
            }
        }
        for (offset, block) in [
            (CLI_SET_NAME_OFFSET, set_name),
            (CLI_COMMAND_NAME_OFFSET, command_name_bstr),
            (CLI_COMMAND_FILE_OFFSET, command_file),
            (CLI_PROMPT_OFFSET, prompt),
        ] {
            ctx.mem.write_u32(cli + offset, bptr_from_addr(block));
        }
        ctx.mem
            .write_u32(cli + CLI_FAIL_LEVEL_OFFSET, crate::dosfile::RETURN_ERROR);
        ctx.mem
            .write_u32(cli + CLI_BACKGROUND_OFFSET, crate::dosfile::DOSTRUE);
        ctx.mem.write_u32(cli + CLI_STANDARD_INPUT_OFFSET, input);
        ctx.mem
            .write_u32(cli + CLI_DEFAULT_STACK_OFFSET, stack_size / 4);
        ctx.mem.write_u32(task + PR_CLI_OFFSET, bptr_from_addr(cli));
    }
    if spec.seglist != 0 {
        ctx.dos.process_seglists.insert(task, spec.seglist);
    }

    // Last, so a failure above leaves no duplicated lock or parked state
    // behind for a process that never starts.
    let caller_home_dir = ctx.mem.read_u32(parent + PR_HOMEDIR_OFFSET);
    let (mut child_state, current_dir, home_dir) = ctx.dos.new_process_state(
        ctx.heap,
        ctx.mem,
        spec.current_dir,
        spec.home_dir,
        caller_home_dir,
        spec.copy_vars,
    );
    // The arguments (`SystemTagList`'s command line) are also what the
    // child's `ReadArgs(NULL)` reads from its `Input()`, as `RunCommand`
    // arranges for its command.
    if let Some(bytes) = &spec.args {
        child_state.input_buf = bytes.clone();
    }
    // The child's `pr_LocalVars`: a node of its own for each variable it
    // got, named as the caller spelled it. If the heap is full, the child's
    // `FindVar` builds it later.
    let list = task + PR_LOCALVARS_OFFSET;
    crate::execlist::init_list_header(ctx.mem, list);
    let names = ctx.dos.local_var_names(ctx.mem);
    for (name, content) in crate::dosvar::spelled_local_vars(&child_state.local_vars, &names) {
        if let Ok(blocks) =
            crate::dosvar::link_local_var_node(ctx.heap, ctx.mem, Some(list), &name, &content)
        {
            child_state
                .local_var_nodes
                .insert(crate::dosvar::local_key(&name), blocks);
        }
    }
    ctx.mem.write_u32(task + PR_CURRENT_DIR_OFFSET, current_dir);
    ctx.mem.write_u32(task + PR_HOMEDIR_OFFSET, home_dir);
    if current_dir != 0 {
        let flags = ctx.mem.read_u32(task + PR_FLAGS_OFFSET);
        ctx.mem
            .write_u32(task + PR_FLAGS_OFFSET, flags | PRF_FREECURRDIR);
    }
    ctx.dos.parked_procs.insert(task, child_state);

    let mut a = [0u32; 8];
    a[0] = args;
    a[7] = sp;
    let mut d = [0u32; 8];
    d[0] = args_len;
    let snapshot = crate::cpu::RegisterSnapshot {
        d,
        a,
        pc: spec.entry,
        // A new task starts in user mode with a clear status register, as
        // exec's `AddTask` and DOS's `CreateNewProc` make it (issue #422),
        // not with whatever status the spawning task is calling from.
        sr: USER_SR,
        // A reset FPU (FPCR 0: round to nearest, no exceptions enabled),
        // not whatever the spawning task left in the registers: `None`
        // would make the child's first restore skip the FPU and inherit
        // the parent's rounding mode and FP0-FP7 (issue #359).
        fpu: Some(crate::cpu::FpuState::default()),
    };
    ctx.tasks.spawn_ready(task, snapshot, stack_block, sp_upper);
    Some(task)
}

/// The stub handler bound to [`crate::dispatch::TASK_EXIT_STUB_ADDR`]
/// (issue #121): a `CreateNewProc` child task fell off the end of its
/// `NP_Entry` without calling anything terminal itself. The current
/// task (whichever one just `rts`'d into this stub) is gone -- see
/// [`crate::taskswitch::TaskScheduler::terminate_current`]'s doc for
/// what that does and doesn't clean up.
///
/// If no other task is ready, a pending timer request may still wake
/// one, so it is fired early, as [`wait_handler`] does when every task
/// is blocked: a task that ends while the only other one waits on a
/// timer (a joined thread whose joiner then does a timed condition
/// wait) is not a deadlock.
///
/// First, as real DOS does, the standard handles that the process's
/// `pr_Flags` say to close (`NP_CloseInput`/`NP_CloseOutput`/
/// `NP_CloseError`) are closed: whatever `pr_CIS`/`pr_COS`/`pr_CES`
/// hold by now, which is why libpthread clears `pr_CIS` once it has
/// read its slot number from it.
///
/// Issue #254: real `dos.library` frees a process's stack and `struct
/// Process` when it ends -- this didn't, leaving roughly one stack's
/// worth of guest heap permanently allocated per `CreateNewProc`'d
/// task, noticeable after many short-lived ones (codewiz's repro: 50
/// processes with 64 KB stacks each). Every address needed is
/// recoverable from the exiting task's own struct, read out *before*
/// any of it is freed (freeing may poison the block's bytes, e.g.
/// under `--sanitize`'s quarantine): the stack block (`tc_SPLower`,
/// the same address [`crate::exectask::create_new_proc_handler`]
/// originally allocated it at and handed to
/// [`crate::taskswitch::TaskScheduler::spawn_ready`] -- not whatever
/// `A7`/`tc_SPLower` happen to read if the task `StackSwap`ped onto a
/// *different* stack and never swapped back, which stays leaked same
/// as before), the process-name string (`ln_Name`), and the
/// `NP_Arguments` copy (`pr_Arguments`, if any -- most callers pass
/// none). The `struct Process` itself is freed last, once nothing
/// above still needs to read it. Each address was allocated exactly
/// once, by this same task's own `CreateNewProc` call, and never
/// freed anywhere else, so a failed free here would mean a real
/// double-free/corruption bug in this runtime, not a guest one --
/// worth failing loudly over rather than silently leaking again.
pub(crate) fn task_exit_stub_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    // An `AddTask` task whose `finalPC` was NULL (issue #461): the stub
    // is exec's "general finalizer", which is `RemTask(NULL)` -- there
    // is no `struct Process` here to read a CLI or exit hook out of.
    if ctx.tasks.is_added_task(task) {
        if ctx.tasks.switch_hook_in_flight() {
            return Err(DispatchError::HandlerFailed {
                library: "exec.library".to_string(),
                lvo: -288,
                handler_name: "RemTask".to_string(),
                message: "a tc_Switch/tc_Launch hook returned into exec's task finaliser: the \
                          hook's own stack frame is gone"
                    .to_string(),
            });
        }
        return rem_current_added_task(ctx);
    }
    // The program's own `rts` left its return code in D0. A process
    // that has a CLI reports it there, which is where a command's
    // return code lives (`cli_ReturnCode`).
    let rc = ctx.cpu.data_register(DataRegister(0));
    let cli = crate::guestmem::addr_from_bptr(ctx.mem.read_u32(task + PR_CLI_OFFSET));
    if cli != 0 {
        ctx.mem.write_u32(cli + CLI_RETURN_CODE_OFFSET, rc);
    }

    // NP_ExitCode: DOS calls it as the process ends, in the process's
    // own context, `D0` = return code, `D1` = NP_ExitData -- libnix's
    // popen() signals the parent that way. It is guest code, so it runs
    // through the trampoline and the rest of the exit follows in the
    // continuation.
    let hook = ctx.mem.read_u32(task + PR_EXITCODE_OFFSET);
    if hook != 0 {
        let data = ctx.mem.read_u32(task + PR_EXITDATA_OFFSET);
        ctx.mem.write_u32(task + PR_EXITCODE_OFFSET, 0);
        ctx.cpu.set_data_register(DataRegister(0), rc);
        ctx.cpu.set_data_register(DataRegister(1), data);
        ctx.continuations
            .trampoline(ctx.cpu, ctx.mem, hook, finish_task_exit::<C>);
        return Ok(());
    }
    finish_task_exit(ctx)
}

/// The rest of [`task_exit_stub_handler`], once any `NP_ExitCode`
/// routine has returned. The exiting task loses the CPU for good, so its
/// `tc_Switch` hook (if `TF_SWITCH`) runs now, *before* anything is
/// freed -- it executes on this task's own stack and may read its
/// `struct Process`, which [`release_exited_task`] is about to free. The
/// switch away from the freed task then skips the hook
/// ([`crate::taskswitch::TaskScheduler::is_exiting`]). Before issue #359
/// the hook ran after the free, on freed memory.
fn finish_task_exit<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    run_switch_hook_then(ctx, release_exited_task)
}

/// Runs the current task's `tc_Switch` (if `TF_SWITCH` asks for one and
/// no hook is already in flight) through the trampoline, then `then`;
/// or just `then`. Shared by the two ways a task ends for good --
/// [`finish_task_exit`] for a process, [`rem_current_added_task`] for an
/// `AddTask` task -- both of which must run the hook *before* freeing
/// the task's memory, which `then` does.
fn run_switch_hook_then<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    then: fn(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    if ctx.mem.read_u8(task + TC_FLAGS) & TF_SWITCH != 0 && !ctx.tasks.switch_hook_in_flight() {
        let tc_switch = ctx.mem.read_u32(task + TC_SWITCH_OFFSET);
        if tc_switch != 0 {
            ctx.tasks.begin_switch_hook();
            ctx.continuations
                .trampoline(ctx.cpu, ctx.mem, tc_switch, move |ctx| {
                    ctx.tasks.end_switch_hook();
                    then(ctx)
                });
            return Ok(());
        }
    }
    then(ctx)
}

/// The current task is gone (its memory already freed): hands the CPU
/// to the next ready task. With nothing ready, a pending timer request
/// is fired early -- a task that ends while the only other one waits on
/// a timer (a joined thread whose joiner then does a timed condition
/// wait) is not a deadlock; with none pending either, every remaining
/// task is blocked for good and the run fails loudly
/// ([`DispatchError::TaskDeadlock`]) rather than hanging. Host
/// continuations the task still had pending are dropped first: it ended
/// inside a trampolined call, so nothing will return through the stub
/// for them ([`crate::dispatch::ContinuationStack::drop_owned_by`]).
fn leave_ended_task<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.continuations.drop_owned_by(ctx.current_task);
    loop {
        if ctx.tasks.terminate_current(ctx.mem).is_ok() {
            return Ok(());
        }
        if !ctx.timers.fire_earliest(ctx.mem, ctx.tasks) {
            return Err(DispatchError::TaskDeadlock);
        }
    }
}

/// Closes the exiting task's handles, frees what the process owned and
/// switches to the next task -- see [`finish_task_exit`].
fn release_exited_task<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    // A caller of a synchronous `SystemTagList` waiting for this process gets
    // its return code and is woken.
    let cli_bptr = ctx.mem.read_u32(task + PR_CLI_OFFSET);
    let code = match crate::guestmem::addr_from_bptr(cli_bptr) {
        0 => 0,
        cli => ctx.mem.read_u32(cli + CLI_RETURN_CODE_OFFSET) as i32,
    };
    end_dos_waits_on(ctx.dos, ctx.tasks, task, code);
    let flags = ctx.mem.read_u32(task + PR_FLAGS_OFFSET);
    for (flag, offset) in [
        (PRF_CLOSEINPUT, PR_CIS_OFFSET),
        (PRF_CLOSEOUTPUT, PR_COS_OFFSET),
        (PRF_CLOSEERROR, PR_CES_OFFSET),
    ] {
        let bptr = ctx.mem.read_u32(task + offset);
        if flags & flag != 0 && bptr != 0 {
            crate::dospipe::close(ctx, crate::guestmem::addr_from_bptr(bptr));
        }
    }
    // DOS unlocks the current directory when `PRF_FREECURRDIR` is set (see
    // there) and the home directory always: "`dos.library` unlocks it when
    // the process dies" (RKRM *AmigaDOS Manual*, `pr_HomeDir`).
    if flags & PRF_FREECURRDIR != 0 {
        let lock = ctx.mem.read_u32(task + PR_CURRENT_DIR_OFFSET);
        ctx.dos
            .unlock(ctx.heap, crate::guestmem::addr_from_bptr(lock));
    }
    let home = ctx.mem.read_u32(task + PR_HOMEDIR_OFFSET);
    ctx.dos
        .unlock(ctx.heap, crate::guestmem::addr_from_bptr(home));
    // The `FindVar` structures of this process's local variables (its
    // variables themselves go with its `ProcessState`).
    for blocks in std::mem::take(&mut ctx.dos.local_var_nodes).into_values() {
        for addr in &blocks[..3] {
            let _ = ctx.heap.free(*addr);
        }
    }
    // Abandon this task's own still-pending TR_ADDREQUESTs rather than
    // letting them fire later against an ioreq address this task's own
    // exit may leave free for the heap to hand out again -- see
    // PendingTimer::owner_task's doc.
    ctx.timers.remove_owned_by(task);
    ctx.bsdsocket.forget_task(task);

    let stack_block = ctx.mem.read_u32(task + TC_SPLOWER);
    let name_addr = ctx.mem.read_u32(task + LN_NAME);
    let args_addr = ctx.mem.read_u32(task + PR_ARGUMENTS_OFFSET);
    // Only if `tc_SPLower` still names a live allocation: a task that
    // `StackSwap`ped onto some other stack and never swapped back
    // before exiting leaves `tc_SPLower` naming that *other* stack
    // instead (StackSwap's whole contract is overwriting it) -- not
    // this runtime's own heap allocation to free, and possibly not a
    // heap allocation at all. Leaked in that case, same as every
    // CreateNewProc child's stack was before this fix.
    if ctx.heap.size_of_live_alloc(stack_block).is_some() {
        ctx.heap
            .free(stack_block)
            .unwrap_or_else(|e| panic!("exiting task's own stack block: {e}"));
    }
    // These fields are the guest's to change (`ln_Name = "static"` is the usual
    // way a process renames itself), so the pointers read back here may no
    // longer name a block of ours: a failed free is not a host invariant
    // breaking, and must not panic the host.
    let _ = ctx.heap.free(name_addr);
    if args_addr != 0 {
        let _ = ctx.heap.free(args_addr);
    }
    // A process started with its own CLI (`SystemTagList`) owns that
    // struct and its command-name BSTR; one loaded from a seglist owns
    // that too.
    let cli = crate::guestmem::addr_from_bptr(ctx.mem.read_u32(task + PR_CLI_OFFSET));
    if cli != 0 {
        // Its command path (`cli_CommandDir`) goes with it: the lock and the
        // node of each directory (`seed_command_dirs`, or a `Path ADD`).
        let mut node = ctx.mem.read_u32(cli + CLI_COMMAND_DIR_OFFSET);
        for _ in 0..1024 {
            if node == 0 {
                break;
            }
            let at = crate::guestmem::addr_from_bptr(node);
            let (next, lock) = (ctx.mem.read_u32(at), ctx.mem.read_u32(at + 4));
            if lock != 0 {
                ctx.dos
                    .unlock(ctx.heap, crate::guestmem::addr_from_bptr(lock));
            }
            let _ = ctx.heap.free(at);
            node = next;
        }
        let name_bstr =
            crate::guestmem::addr_from_bptr(ctx.mem.read_u32(cli + CLI_COMMAND_NAME_OFFSET));
        let _ = ctx.heap.free(name_bstr);
        // Its other buffers, which `spawn_process` makes, or a `SetPrompt`
        // or `SetCurrentDirName` on a CLI without them does. Not every
        // block is ours to free (a program may have pointed a field at
        // its own), so a failed free is not an error.
        for offset in [
            CLI_SET_NAME_OFFSET,
            CLI_COMMAND_FILE_OFFSET,
            CLI_PROMPT_OFFSET,
        ] {
            let buffer = crate::guestmem::addr_from_bptr(ctx.mem.read_u32(cli + offset));
            if buffer != 0 {
                let _ = ctx.heap.free(buffer);
            }
        }
        let _ = ctx.heap.free(cli);
    }
    // `NP_FreeSeglist`: the seglist is the guest's, so it may already be
    // gone (`UnLoadSeg`'d by the caller, or shared with another child
    // that freed it) -- a guest bug to report, not a host invariant.
    if let Some(seglist) = ctx.dos.process_seglists.remove(&task)
        && let Err(e) = ctx.dos.unload_seg(ctx.heap, ctx.mem, seglist)
    {
        return Err(DispatchError::HandlerFailed {
            library: "dos.library".to_string(),
            lvo: -498,
            handler_name: "CreateNewProc".to_string(),
            message: format!("process ended with NP_FreeSeglist, but its seglist is gone: {e}"),
        });
    }
    ctx.heap
        .free(task)
        .unwrap_or_else(|e| panic!("exiting task's own struct Process: {e}"));

    leave_ended_task(ctx)
}

/// `FindTask` (LVO -294): `A1` = task name, or `NULL` for the current
/// task. See the module docs' "`FindTask`" section.
fn find_task_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(1));
    let result = if name_ptr == 0 {
        ctx.current_task
    } else {
        let name = crate::guestmem::read_c_string(ctx.mem, name_ptr);
        let current_name = ctx.mem.read_u32(ctx.current_task + LN_NAME);
        if current_name != 0 && crate::guestmem::read_c_string(ctx.mem, current_name) == name {
            ctx.current_task
        } else {
            let base = crate::dispatch::EXEC_LIBRARY_BASE;
            let ready = base + crate::dispatch::EXEC_BASE_TASKREADY_OFFSET;
            let wait = base + crate::dispatch::EXEC_BASE_TASKWAIT_OFFSET;
            match crate::execlist::find_name_impl(ctx.mem, ready, &name) {
                0 => crate::execlist::find_name_impl(ctx.mem, wait, &name),
                found => found,
            }
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `SetTaskPri` (LVO -300): `A1` = `struct Task*`, `D0` = new priority.
/// `D0` = the old priority, sign-extended. clib2's exit code calls it
/// to restore the priority its startup saved.
///
/// Issue #254: an earlier version of this handler treated setting a
/// task's own priority to the value it already had as a yield point,
/// based on a mistaken reading of the idiom -- real exec's scheduler
/// only reschedules out of `SetTaskPri` when the calling task's new
/// priority actually drops *below* some ready task's, never on a tie
/// (confirmed against real exec, reported by codewiz: same-priority
/// `SetTaskPri` keeps the CPU, and it's a lower-then-restore pair --
/// `SetTaskPri(self, pri - 1); SetTaskPri(self, pri);`, the pattern
/// AmigaPorts/gcc's `__gthread_yield()` uses -- that hands it to an
/// equal, during the lowering call only). [`TaskScheduler::
/// reschedule_if_outranked`] implements that real rule; only called
/// for the *current* task setting its own priority -- one task
/// changing another's priority (real, if less common, usage) isn't a
/// reschedule point for either of them.
fn set_task_pri_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.cpu.address_register(AddressRegister(1));
    let new_pri = ctx.cpu.data_register(DataRegister(0)) as u8;
    let old_pri = ctx.mem.read_u8(task.wrapping_add(crate::execlist::LN_PRI)) as i8;
    ctx.mem
        .write_u8(task.wrapping_add(crate::execlist::LN_PRI), new_pri);
    ctx.cpu
        .set_data_register(DataRegister(0), old_pri as i32 as u32);
    if task == ctx.current_task {
        ctx.tasks.request_reschedule_if_outranked(new_pri as i8);
    }
    Ok(())
}

/// `AT_DeadEnd` (bit 31, `0x80000000`), per `<exec/alerts.h>` -- set in
/// `alertNum` when the condition is fatal (system integrity can no
/// longer be guaranteed; a real kernel typically reboots or hangs
/// rather than returning to the caller). Clear means "recoverable":
/// real `Alert()` flashes the power light / shows a requester and
/// returns to the caller so execution continues.
const AT_DEAD_END: u32 = 0x8000_0000;

/// `alertNum`'s `SubSysId` field (bits 24-30, 7 bits), per
/// `<exec/alerts.h>`'s documented layout: `D | SubSysId(7) |
/// GeneralError(8) | SubSystemSpecificError(16)`.
const ALERT_SUBSYS_ID_SHIFT: u32 = 24;
const ALERT_SUBSYS_ID_MASK: u32 = 0x7F;
/// `alertNum`'s `General Error` field (bits 16-23, 8 bits).
const ALERT_GENERAL_SHIFT: u32 = 16;
const ALERT_GENERAL_MASK: u32 = 0xFF;
/// `alertNum`'s `SubSystem Specific Error` field (bits 0-15, 16 bits).
const ALERT_SPECIFIC_MASK: u32 = 0xFFFF;

/// `Alert` (LVO -108): `D7` = `alertNum` (per [`crate::lvos::exec::EXEC_LVOS`],
/// already verified against a primary source). This runtime has no
/// Guru Meditation display to show, so both cases are handled as
/// honestly as a headless runtime can: a recoverable alert
/// ([`AT_DEAD_END`] clear) is impossible to usefully act on either, so
/// it's simply logged (see below) and returned from, matching real
/// `Alert()`'s documented "flashes and returns" behavior for this
/// case. A dead-end alert ([`AT_DEAD_END`] set) means the guest itself
/// has declared system integrity can no longer be guaranteed, so this
/// fails loudly instead of pretending to continue past it -- the real
/// machine wouldn't either.
///
/// Unlike every other handler in this runtime, `Alert` always prints
/// its own diagnostic straight to stderr, unconditionally (not gated
/// behind `--verbose`/`--snoop`): on real hardware a Guru Meditation
/// is never silent, and a *recoverable* alert in particular would
/// otherwise vanish without a trace the moment the guest continues
/// past it -- there's no later error for anything to surface it
/// through. `dos/dispatch.rs`'s module docs on `CallInfo::detail`
/// explain why ad hoc `eprintln!`s in handlers are otherwise
/// discouraged; this is the deliberate, documented exception, for the
/// same reason a dead-end `HandlerFailed`'s message is never
/// optional. Found needed while running the real `AmiSnap` binary
/// (`~/src/amisnap`): `PC - EXEC_LIBRARY_BASE == -108` exactly matched
/// this LVO in the `UnknownCall` diagnostic's candidate list, i.e. the
/// guest really was calling `Alert()`, not some math/AmiSSL library (a
/// wrong initial guess -- `amisslmaster.library` is opened
/// conditionally and this runtime never even attempts it).
fn alert_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let alert_num = ctx.cpu.data_register(DataRegister(7));
    let dead_end = alert_num & AT_DEAD_END != 0;
    let subsys_id = (alert_num >> ALERT_SUBSYS_ID_SHIFT) & ALERT_SUBSYS_ID_MASK;
    let general = (alert_num >> ALERT_GENERAL_SHIFT) & ALERT_GENERAL_MASK;
    let specific = alert_num & ALERT_SPECIFIC_MASK;
    eprintln!(
        "volamos: Alert({alert_num:#010x}): {} -- SubSysId={subsys_id:#04x} \
         GeneralError={general:#04x} SpecificError={specific:#06x}",
        if dead_end {
            "AT_DeadEnd"
        } else {
            "AT_Recovery"
        }
    );
    if dead_end {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -108,
            handler_name: "Alert".to_string(),
            message: format!(
                "Alert({alert_num:#010x}): AT_DeadEnd set -- the guest has declared system \
                 integrity can no longer be guaranteed; a real machine would reboot or hang \
                 here rather than return to the caller"
            ),
        });
    }
    Ok(())
}

/// `SetSignal` (LVO -306): `D0` = new signal bits, `D1` = mask of which
/// bits to change. Returns the *old* `tc_SigRecvd` in `D0`, then applies
/// `(tc_SigRecvd & !mask) | (newSignals & mask)` -- the standard
/// AmigaOS "read-modify-write under a mask" `SetSignal` contract.
fn set_signal_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let new_signals = ctx.cpu.data_register(DataRegister(0));
    let signal_mask = ctx.cpu.data_register(DataRegister(1));
    let task = ctx.current_task;

    let old = ctx.mem.read_u32(task + TC_SIGRECVD);
    let updated = (old & !signal_mask) | (new_signals & signal_mask);
    ctx.mem.write_u32(task + TC_SIGRECVD, updated);
    ctx.cpu.set_data_register(DataRegister(0), old);
    Ok(())
}

/// `SetExcept` (LVO -312): same `newSignals`/`mask` contract as
/// [`set_signal_handler`], but against `tc_SigExcept`. See the module
/// docs' "`SetExcept`" section -- tracked, never delivered.
fn set_except_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let new_signals = ctx.cpu.data_register(DataRegister(0));
    let signal_mask = ctx.cpu.data_register(DataRegister(1));
    let task = ctx.current_task;

    let old = ctx.mem.read_u32(task + TC_SIGEXCEPT);
    let updated = (old & !signal_mask) | (new_signals & signal_mask);
    ctx.mem.write_u32(task + TC_SIGEXCEPT, updated);
    ctx.cpu.set_data_register(DataRegister(0), old);
    Ok(())
}

/// `AllocSignal` (LVO -330): `D0` = requested signal number, or `-1` for
/// "any free bit". Searches `tc_SigAlloc` from bit 31 down to bit 0 (so
/// an "any" request prefers the application-range high bits over the
/// system-reserved low ones, matching real `AllocSignal`'s own
/// preference, without hard-excluding the low bits if every high one is
/// exhausted). Returns the allocated bit number in `D0`, or `-1` if the
/// specific bit requested was already allocated (or, for "any", if
/// every bit is allocated).
///
/// `signalNum` is a real `BYTE` parameter (`clib/exec_protos.h`): only
/// `D0`'s low byte is meaningful, the upper three bytes are whatever a
/// real C compiler's calling convention happened to leave there (never
/// guaranteed sign-extended). Reading the full 32-bit `D0` as `requested`
/// treated `AllocSignal(-1)` as `255` instead of `-1` whenever a real
/// compiler didn't happen to zero those upper bytes -- caught via a real
/// conformance suite (`bsdsocktest`'s own `alloc_signal()`/`AllocSignal
/// (-1)` wrapper, real SAS/C-compiled) failing every single signal
/// allocation, even the very first one on a freshly booted task.
fn alloc_signal_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let requested = (ctx.cpu.data_register(DataRegister(0)) as u8) as i8 as i32;
    let task = ctx.current_task;
    let alloc = ctx.mem.read_u32(task + TC_SIGALLOC);

    let found = if requested == -1 {
        (0..32).rev().find(|&bit| alloc & (1 << bit) == 0)
    } else if (0..32).contains(&requested) {
        let bit = requested as u32;
        (alloc & (1 << bit) == 0).then_some(bit)
    } else {
        None
    };

    match found {
        Some(bit) => {
            ctx.mem.write_u32(task + TC_SIGALLOC, alloc | (1 << bit));
            // The autodoc: "The signal associated with the bit will be
            // properly initialized (cleared)". A bit received after a
            // FreeSignal must not satisfy the new owner's first Wait.
            let recvd = ctx.mem.read_u32(task + TC_SIGRECVD);
            ctx.mem.write_u32(task + TC_SIGRECVD, recvd & !(1 << bit));
            ctx.cpu.set_data_register(DataRegister(0), bit);
        }
        None => {
            ctx.cpu.set_data_register(DataRegister(0), u32::MAX); // -1
        }
    }
    Ok(())
}

/// `FreeSignal` (LVO -336): `D0` = signal number to free, or `-1`
/// (a documented no-op -- real `FreeSignal(-1)` does nothing). Out-of-
/// range values (not `-1` and not `0..32`) are also treated as a no-op
/// rather than an error, since there's no bit to clear. Same real `BYTE`
/// parameter caveat as [`alloc_signal_handler`] -- only `D0`'s low byte
/// is meaningful.
fn free_signal_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let signal_num = (ctx.cpu.data_register(DataRegister(0)) as u8) as i8 as i32;
    if !(0..32).contains(&signal_num) {
        return Ok(());
    }
    let task = ctx.current_task;
    let alloc = ctx.mem.read_u32(task + TC_SIGALLOC);
    ctx.mem
        .write_u32(task + TC_SIGALLOC, alloc & !(1 << signal_num));
    Ok(())
}

/// `AllocTrap` (LVO -342): `D0`'s low word, as a signed `WORD`, is the
/// trap number `0..16`, or a negative number for any free one. `D0` = the
/// number of the trap handed out (the highest free one, as `AllocSignal`
/// hands out signals), `D0` unchanged when the requested one was free, or
/// `-1`. As on AmigaOS (an A4000 under amiberry): `AllocTrap(-1)` gives 14
/// to a new task, `0x0000FFFF` means any, `0x8000000F` asks for trap 15,
/// and `0x00010003` takes trap 3 and returns `0x00010003`.
fn alloc_trap_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let requested = ctx.cpu.data_register(DataRegister(0)) as u16 as i16;
    let task = ctx.current_task;
    let alloc = ctx.mem.read_u16(task + TC_TRAPALLOC);

    let found = if requested < 0 {
        (0..16).rev().find(|&bit| alloc & (1 << bit) == 0)
    } else if requested < 16 {
        let bit = requested as u32;
        (alloc & (1 << bit) == 0).then_some(bit)
    } else {
        None
    };

    match found {
        Some(bit) => {
            ctx.mem.write_u16(task + TC_TRAPALLOC, alloc | (1 << bit));
            if requested < 0 {
                ctx.cpu.set_data_register(DataRegister(0), bit);
            }
        }
        None => ctx.cpu.set_data_register(DataRegister(0), u32::MAX), // -1
    }
    Ok(())
}

/// `FreeTrap` (LVO -348): `D0`'s low word is a trap number from
/// [`alloc_trap_handler`]. A negative one, or one from 16 up, is a no-op,
/// as on AmigaOS.
fn free_trap_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let trap_num = i32::from(ctx.cpu.data_register(DataRegister(0)) as u16 as i16);
    if !(0..16).contains(&trap_num) {
        return Ok(());
    }
    let task = ctx.current_task;
    let alloc = ctx.mem.read_u16(task + TC_TRAPALLOC);
    ctx.mem
        .write_u16(task + TC_TRAPALLOC, alloc & !(1 << trap_num));
    Ok(())
}

/// `Wait` (LVO -318): `D0` = signal set to wait for. See the module
/// docs' "`Wait`: trapping unrunnable blocking waits" section, and
/// [`crate::taskswitch`]'s module doc for the issue #121 blocking path
/// below, which replaces what used to be an unconditional failure.
fn wait_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let signal_set = ctx.cpu.data_register(DataRegister(0));
    let task = ctx.current_task;
    fold_pending_host_break(ctx.mem, ctx.tasks);
    ctx.timers.fire_due(ctx.mem, ctx.tasks);

    loop {
        let recvd = ctx.mem.read_u32(task + TC_SIGRECVD);
        let satisfied = recvd & signal_set;
        if satisfied != 0 {
            ctx.mem.write_u32(task + TC_SIGRECVD, recvd & !satisfied);
            ctx.mem.write_u32(task + TC_SIGWAIT, 0);
            ctx.cpu.set_data_register(DataRegister(0), satisfied);
            return Ok(());
        }

        // Nothing satisfied: record what we were waiting for
        // (best-effort fidelity -- a real kernel leaves tc_SigWait set
        // exactly like this while the task is actually suspended),
        // then try to block and switch to another runnable task
        // (issue #121) rather than failing outright.
        // `block_current_on_signal` takes `ctx.trap_pc`, not
        // `ctx.cpu.pc()`, as the resume address -- see that method's
        // and `crate::taskswitch`'s doc for why: resuming this task
        // later means re-trapping into this exact `Wait` call from
        // scratch, which is also why there's nothing here that
        // "remembers" to deliver `satisfied` on wake -- the re-entered
        // call above does that fresh.
        // A software interrupt still to run (one the timer check just
        // queued, issue #463) may be what signals us: run it first.
        if crate::execint::retry_after_softints(ctx)? {
            return Ok(());
        }
        ctx.mem.write_u32(task + TC_SIGWAIT, signal_set);
        if ctx
            .tasks
            .block_current_on_signal(ctx.cpu, ctx.mem, ctx.trap_pc, signal_set)
            .is_ok()
        {
            return Ok(());
        }

        // No other task is runnable. If a timer request is still
        // pending (issue #237, sub-problem #2: e.g. a condvar-with-
        // timeout `Wait` racing a `timerequest`'s signal against
        // another task's), it is the only event left that could ever
        // make progress in this single-process cooperative model --
        // refusing to fire it early doesn't make the wait any more
        // "real", it just turns an elapsed timer into a permanent
        // deadlock. Fire the earliest one and retry; this loop ends
        // either once something's satisfied or once there are no more
        // pending timers to fall back on.
        // A guest waiting for a console break key (issue #315) on a raw
        // console is also woken by the user: wait for the terminal, up to
        // the earliest pending timer if there is one, deliver whatever it
        // raised and look again. Once that timer is due (or the terminal
        // has hung up) fall through to firing it.
        if signal_set & (SIGBREAKF_CTRL_C | SIGBREAKF_CTRL_D | SIGBREAKF_CTRL_E | SIGBREAKF_CTRL_F)
            != 0
            && crate::hostterm::stdin_is_raw()
        {
            let deadline = ctx.timers.earliest_deadline();
            // Under `--clock-mhz` the deadline is in emulated time, which the
            // terminal wait (a host-time poll) cannot be given, and which does
            // not pass while the guest waits: skip it and let the timer fire,
            // the clock jumping to it. With no timer pending there is
            // nothing to fire and the console is the only thing that can wake
            // the task, on the host's time.
            let wait_on_console = match deadline {
                None => true,
                Some(d) => !ctx.timers.is_emulated() && ctx.timers.now() < d,
            };
            if wait_on_console && crate::hostterm::wait_for_console_input_until(deadline) {
                crate::hostterm::pump_console_breaks_now();
                fold_pending_host_break(ctx.mem, ctx.tasks);
                continue;
            }
        }
        if !ctx.timers.fire_earliest(ctx.mem, ctx.tasks) {
            // No other task could ever satisfy this, and no pending
            // timer either -- a real deadlock, not just "no
            // scheduler": fail loudly instead of hanging the host
            // process forever, the same posture every single-task
            // stand-in in this module already used before issue #121's
            // scheduler existed.
            return Err(DispatchError::HandlerFailed {
                library: "exec.library".to_string(),
                lvo: -318,
                handler_name: "Wait".to_string(),
                message: format!(
                    "Wait({signal_set:#010x}) would deadlock: no other task is runnable, no \
                     timer request is pending, and none of the requested signals are \
                     currently pending in tc_SigRecvd"
                ),
            });
        }
    }
}

/// `Signal` (LVO -324): `A1` = target task, `D0` = signal bits to set.
/// `target` must be the current task or a task [`crate::taskswitch::
/// TaskScheduler`] actually knows about (issue #121: created via
/// `CreateNewProc` and not yet exited) -- anything else fails loudly,
/// since it can't plausibly refer to a real task (almost certainly a
/// guest bug, e.g. a stale or uninitialized task pointer).
///
/// `Signal` itself never switches tasks, matching real hardware: it
/// only marks a blocked target `Ready` if the newly-set bits intersect
/// what it's waiting for. The target only actually runs once some
/// later switch point (on either task) picks it -- see
/// `crate::taskswitch`'s module doc.
fn signal_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let target = ctx.cpu.address_register(AddressRegister(1));
    let signals = ctx.cpu.data_register(DataRegister(0));

    if target != ctx.current_task && !ctx.tasks.is_known(target) {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -324,
            handler_name: "Signal".to_string(),
            message: format!(
                "Signal({target:#010x}, {signals:#010x}): unknown task -- not the current \
                 task ({:#010x}) and not a task this runtime created",
                ctx.current_task
            ),
        });
    }

    let recvd = ctx.mem.read_u32(target + TC_SIGRECVD);
    let recvd = recvd | signals;
    ctx.mem.write_u32(target + TC_SIGRECVD, recvd);
    if target != ctx.current_task {
        ctx.tasks.wake_if_signal_matches(target, recvd);
    }
    Ok(())
}

/// `dos.library`'s `CheckSignal` (LVO -792): `D1` = mask of signals to
/// check. Returns (and clears) the intersection of `tc_SigRecvd` and the
/// mask, folding in any pending host break first -- see the module
/// docs -- and any due timer request (issue #237, sub-problem #2): a
/// polling loop that uses `CheckSignal` instead of blocking in `Wait`
/// still needs a `TR_ADDREQUEST`'s signal to actually arrive.
fn check_signal_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let mask = ctx.cpu.data_register(DataRegister(1));
    let task = ctx.current_task;
    fold_pending_host_break(ctx.mem, ctx.tasks);
    ctx.timers.fire_due(ctx.mem, ctx.tasks);

    let recvd = ctx.mem.read_u32(task + TC_SIGRECVD);
    let hit = recvd & mask;
    ctx.mem.write_u32(task + TC_SIGRECVD, recvd & !hit);
    ctx.cpu.set_data_register(DataRegister(0), hit);
    Ok(())
}

/// `exec.library`'s `AddTask` (LVO -282): `A1` = `struct Task*`, `A2` =
/// initial PC, `A3` = final PC; `D0` = the task (the V36+ success
/// return). Semantics per the NDK 3.2 `exec.doc` autodoc:
///
/// - The initial stack is built "starting at the SPREG location
///   specified in the task control block (not from SPUPPER)", so static
///   data the creator put above `tc_SPReg` survives; `finalPC` "is
///   placed on the stack as if it were the outermost return address"
///   -- the task's `A7` starts at `tc_SPReg - 4`, pointing at it. A NULL
///   `finalPC` means "the system will use a general finalizer", which
///   is `RemTask(NULL)`: here [`crate::dispatch::TASK_EXIT_STUB_ADDR`],
///   whose handler tells an added task from a process (see
///   [`task_exit_stub_handler`]). amiga.lib's `CreateTask` always passes
///   NULL (libnix's `CreateTask.c`, the NDK's reimplementation).
/// - "A task's initial registers are set to zero (except the PC)" --
///   and `A7`. `SR` is the caller's, and the FPU is reset, for the same
///   reasons [`spawn_process`] gives.
/// - "A reschedule will be run; the task with the highest priority in
///   the system will start to execute (this may or may not be the new
///   task)": the new task is made ready and, if its `ln_Pri` outranks
///   the caller's, the caller yields to it once this call's own
///   epilogue has run -- the same deferred reschedule `SetTaskPri` uses
///   ([`TaskScheduler::request_reschedule_if_outranked`], which real exec
///   also holds back inside a `Forbid()`). An equal or lower priority
///   leaves the caller running, as on real exec, so a creator that then
///   `Wait`s for the task's handshake switches to it there.
/// - `tc_MemEntry`: "If no initialization has been done, a NewList will
///   need to be performed" -- a zeroed list header (the autodoc's "all
///   unset fields must be zero") is initialised here so `RemTask` can
///   always walk it. `CreateTask` has already `NewList`ed it and added
///   its `AllocEntry` result.
/// - `ln_Type` becomes `NT_TASK`, `tc_SigAlloc` starts as the 16
///   system-reserved signals (`SysBase->TaskSigAlloc`,
///   [`SIG_SYSTEM_RESERVED`]) and
///   `tc_IDNestCnt`/`tc_TDNestCnt` as -1, as real `AddTask` sets them
///   (AROS `rom/exec/addtask.c`) -- a `CreateTask` TCB is `MEMF_CLEAR`
///   and would otherwise hand `AllocSignal(-1)` the break signals.
/// - `tc_State` becomes `TS_READY`. Later, like every task's, it and the
///   task's place on `ExecBase->TaskReady` or `TaskWait` are kept by
///   [`crate::taskswitch::TaskScheduler::sync_exec_lists`] (this runtime
///   keeps task state host-side, see [`crate::taskswitch`]) before guest
///   code runs, so a guest that walks those lists finds the task.
///
/// The stack bounds come from `tc_SPLower`/`tc_SPUpper`, which also
/// retarget the sanitizer's tracked stack region at every switch into
/// the task, exactly as for a `CreateNewProc` child. A TCB with no
/// usable stack (`tc_SPReg` of 0, or outside `tc_SPLower..=tc_SPUpper`,
/// or `tc_SPLower >= tc_SPUpper`) or a NULL initial PC is refused loudly
/// rather than scheduled to crash later, same posture as `StackSwap`'s
/// struct validation: real exec would run it and guru.
///
/// Before issue #461 this returned success without scheduling anything
/// (the runtime was single-tasking), which `DiskSpeed`'s CPU-availability
/// counter task tolerated by reading as 0% CPU available. Its task now
/// runs whenever the main task blocks, yields or is time-sliced, and
/// the main task gets the CPU back when its `Delay` comes due (within a
/// quantum, see `crate::taskswitch`), so that figure changes:
/// `DiskSpeed` reports a real CPU Speed Rating.
///
/// A task still alive when the main program exits is simply abandoned
/// with the run, as a `CreateNewProc` child is: the whole guest ends with
/// the program, there is no system for the task to keep running in.
fn add_task_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.cpu.address_register(AddressRegister(1));
    let initial_pc = ctx.cpu.address_register(AddressRegister(2));
    let final_pc = ctx.cpu.address_register(AddressRegister(3));
    let fail = |message: String| DispatchError::HandlerFailed {
        library: "exec.library".to_string(),
        lvo: -282,
        handler_name: "AddTask".to_string(),
        message,
    };

    if task == 0 || initial_pc == 0 {
        return Err(fail(format!(
            "AddTask({task:#010x}, initialPC {initial_pc:#010x}): NULL task or initial PC"
        )));
    }
    if task == ctx.current_task || ctx.tasks.is_known(task) {
        return Err(fail(format!(
            "AddTask({task:#010x}): this task is already in the system"
        )));
    }
    let sp_reg = ctx.mem.read_u32(task + TC_SPREG);
    let sp_lower = ctx.mem.read_u32(task + TC_SPLOWER);
    let sp_upper = ctx.mem.read_u32(task + TC_SPUPPER);
    // An odd stack pointer is an address error at the task's first push
    // on a 68000 or 68010, far from this call, and never intended on a
    // later CPU either.
    if sp_lower >= sp_upper
        || sp_reg & 1 != 0
        || sp_reg < sp_lower.wrapping_add(4)
        || sp_reg > sp_upper
        || !ctx.mem.is_mapped(sp_lower, sp_upper - sp_lower)
    {
        return Err(fail(format!(
            "AddTask({task:#010x}): no usable stack -- tc_SPReg {sp_reg:#010x}, tc_SPLower \
             {sp_lower:#010x}, tc_SPUpper {sp_upper:#010x}; the TCB's stack fields must be \
             set up, inside guest memory, before AddTask (amiga.lib's CreateTask does this)"
        )));
    }

    if ctx
        .mem
        .read_u32(task + TC_MEMENTRY + crate::execlist::LH_HEAD)
        == 0
    {
        crate::execlist::init_list_header(ctx.mem, task + TC_MEMENTRY);
    }
    // A NULL tc_TrapCode gets the system's (AROS rom/exec/newaddtask.c:
    // `task->tc_TrapCode = SysBase->TaskTrapCode`).
    if ctx.mem.read_u32(task + TC_TRAPCODE) == 0 {
        let default = ctx.mem.read_u32(
            crate::dispatch::EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_TASKTRAPCODE_OFFSET,
        );
        ctx.mem.write_u32(task + TC_TRAPCODE, default);
    }

    // The outermost return address, at tc_SPReg: finalPC, or exec's
    // general finaliser.
    let sp = sp_reg - 4;
    let final_pc = if final_pc == 0 {
        crate::dispatch::TASK_EXIT_STUB_ADDR
    } else {
        final_pc
    };
    ctx.mem.write_u32(sp, final_pc);
    ctx.mem.write_u8(task + LN_TYPE, NT_TASK);
    ctx.mem.write_u32(task + TC_SIGALLOC, SIG_SYSTEM_RESERVED);
    ctx.mem.write_u16(task + TC_TRAPALLOC, TRAP_SYSTEM_RESERVED);
    ctx.mem.write_u8(task + TC_IDNESTCNT, 0xFF);
    ctx.mem.write_u8(task + TC_TDNESTCNT, 0xFF);
    ctx.mem.write_u8(task + TC_STATE, TS_READY);

    let mut a = [0u32; 8];
    a[7] = sp;
    let snapshot = crate::cpu::RegisterSnapshot {
        d: [0; 8],
        a,
        pc: initial_pc,
        sr: USER_SR,
        fpu: Some(crate::cpu::FpuState::default()),
    };
    ctx.tasks.spawn_ready(task, snapshot, sp_lower, sp_upper);
    ctx.tasks.mark_added_task(task);

    let own_pri = ctx.mem.read_u8(ctx.current_task + crate::execlist::LN_PRI) as i8;
    ctx.tasks.request_reschedule_if_outranked(own_pri);

    ctx.cpu.set_data_register(DataRegister(0), task);
    Ok(())
}

/// `exec.library`'s `RemTask` (LVO -288): `A1` = `struct Task*`, or
/// `NULL` for the calling task. Per the NDK 3.2 `exec.doc` autodoc:
/// "removes a task from the system ... RemTask will automagically free
/// any memory lists attached to the task's tc_MemEntry list. ... A zero
/// value indicates self removal, and will cause the next ready task to
/// begin execution."
///
/// - **Self-removal by an `AddTask` task** (the normal case: amiga.lib's
///   `CreateTask` finaliser, or an explicit `RemTask(NULL)`) -- see
///   [`rem_current_added_task`].
/// - **Another task** that `AddTask` or `CreateNewProc` started: it is
///   dropped from the scheduler whatever its state (ready, or blocked in
///   `Wait`/`ObtainSemaphore`/`Delay`/a pipe), its pending timer
///   requests are abandoned, its parked DOS state is dropped, and its
///   `tc_MemEntry` lists are freed. Its request on a semaphore's
///   `ss_WaitQueue` is unlinked and freed if it was blocked there, and a
///   semaphore handed to it while it slept goes to the next waiter. Any
///   host continuation it had pending (it was inside a trampolined call)
///   is dropped. Anything else it owned leaks, as on real exec
///   ("Removing some other task is very dangerous. Generally it is best
///   to arrange for tasks to call RemTask(0L) on themselves") --
///   including a `CreateNewProc` child's `struct Process` and stack,
///   which DOS would have freed had it exited normally.
/// - **The main program's own task**, from itself or a child, and a
///   **`CreateNewProc` process removing itself**: refused loudly. The CLI
///   process removing itself would leave the real Shell waiting for a
///   return code forever, and a process ends through DOS (returning from
///   its entry, or `Exit`), which runs the exit hook and closes its
///   handles -- `RemTask` would skip all of that; neither is modelled
///   rather than half-done.
/// - **A pointer this runtime never saw** (uninitialised, stale, or a task
///   already removed): a guest bug, refused loudly like `Signal`'s
///   unknown-task check.
fn rem_task_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let mut task = ctx.cpu.address_register(AddressRegister(1));
    if task == 0 {
        task = ctx.current_task;
    }
    let fail = |message: String| DispatchError::HandlerFailed {
        library: "exec.library".to_string(),
        lvo: -288,
        handler_name: "RemTask".to_string(),
        message,
    };

    if task == ctx.current_task {
        if ctx.tasks.is_added_task(task) {
            if ctx.tasks.switch_hook_in_flight() {
                return Err(fail(
                    "RemTask(NULL) from a tc_Switch/tc_Launch hook: the task is mid-switch and \
                     cannot leave the scheduler here; remove it from its own code instead"
                        .to_string(),
                ));
            }
            return rem_current_added_task(ctx);
        }
        return Err(fail(if ctx.tasks.is_main(task) {
            "RemTask(NULL/self): the running program asked to remove its own process -- on a \
             real machine the Shell would wait for its return code forever; a program ends by \
             returning from its entry point or calling Exit()"
                .to_string()
        } else {
            "RemTask(NULL/self) from a CreateNewProc process: not modelled -- a process ends \
             through dos.library (returning from its entry point, or Exit()), which runs its \
             exit hook and closes its handles; RemTask would skip all of that"
                .to_string()
        }));
    }

    if ctx.tasks.is_main(task) {
        return Err(fail(format!(
            "RemTask({task:#010x}): a task asked to remove the main program's own process \
             -- not modelled; the program ends by returning from its entry point"
        )));
    }
    if !ctx.tasks.is_known(task) {
        return Err(fail(format!(
            "RemTask({task:#010x}): unknown task -- not the current task and not a task \
             AddTask or CreateNewProc started (already removed, or a stale pointer)"
        )));
    }

    let mem_lists = mem_entry_lists(ctx.mem, task).map_err(fail)?;
    if let Some(sem) = ctx.tasks.blocked_on_semaphore(task) {
        crate::execsem::remove_waiter(ctx.mem, ctx.heap, sem, task);
    }
    // A semaphore `ReleaseSemaphore` handed to this task while it slept,
    // which it never woke to collect, goes to the next waiter (or free)
    // -- otherwise it would stay owned by a task that no longer exists.
    for sem in ctx.tasks.take_semaphore_grants_of(task) {
        crate::execsem::release_and_hand_over(ctx.mem, ctx.heap, ctx.tasks, sem, task).map_err(
            |_| {
                fail(format!(
                    "RemTask({task:#010x}): the semaphore {sem:#010x} handed to this task while \
                     it slept is not owned by it"
                ))
            },
        )?;
    }
    // A task removed from outside never reached its exit: whoever waited for it
    // (a `SystemTagList` caller) or whatever it had in flight with a guest
    // handler would wait for ever. It ended abnormally, so `RETURN_FAIL`.
    end_dos_waits_on(ctx.dos, ctx.tasks, task, 20);
    ctx.tasks.remove(task);
    ctx.timers.remove_owned_by(task);
    ctx.bsdsocket.forget_task(task);
    ctx.dos.parked_procs.remove(&task);
    ctx.continuations.drop_owned_by(task);
    for list in mem_lists {
        crate::execmem::free_entry_impl(ctx, list)?;
    }
    Ok(())
}

/// What the rest of `dos.library` has to forget when `task` is gone (it ended,
/// or `RemTask` removed it): its request to a guest handler still in flight, and
/// a caller of a synchronous `SystemTagList` parked until it ends, which gets
/// `code` as its return code and is woken.
fn end_dos_waits_on(
    dos: &mut crate::dosfile::DosState,
    tasks: &mut crate::taskswitch::TaskScheduler,
    task: u32,
    code: i32,
) {
    dos.guest_io.abandon(tasks, task);
    let mut woken = Vec::new();
    for wait in dos.system_waits.values_mut() {
        if wait.child == task {
            wait.code = Some(code);
            woken.push(wait.wait_id);
        }
    }
    for wait_id in woken {
        tasks.wake_pipe(wait_id);
    }
}

/// The `MemList` nodes on `task`'s `tc_MemEntry`, head first -- collected
/// before any is freed, because the TCB itself usually lives in the
/// first one (amiga.lib's `CreateTask` allocates the `struct Task` and
/// the stack in a single `AllocEntry`), so the list can't be walked
/// while it is being freed. A zeroed header (never `NewList`ed, as a
/// `CreateNewProc` process's is) is an empty list. A list that never
/// reaches its tail (a TCB overwritten by a stack overflow, a `MemList`
/// added twice) is an error message rather than a host spin, as for
/// `ObtainSemaphoreList` (issue #361).
fn mem_entry_lists<M: AddressSpace>(mem: &M, task: u32) -> Result<Vec<u32>, String> {
    let list = task + TC_MEMENTRY;
    let tail = list + crate::execlist::LH_TAIL;
    let mut nodes = Vec::new();
    let mut node = mem.read_u32(list + crate::execlist::LH_HEAD);
    while node != 0 && node != tail {
        if nodes.len() >= crate::guestmem::MAX_GUEST_LIST_WALK as usize {
            return Err(format!(
                "RemTask({task:#010x}): its tc_MemEntry list never reaches its tail (cyclic, or \
                 the TCB is corrupt)"
            ));
        }
        nodes.push(node);
        node = mem.read_u32(node + crate::execlist::LN_SUCC);
    }
    Ok(nodes)
}

/// `RemTask(NULL)` on an `AddTask` task (issue #461), also exec's
/// default finaliser for one whose `finalPC` was NULL (see
/// [`task_exit_stub_handler`]): the task is gone for good. Its
/// `tc_Switch` runs first if `TF_SWITCH` asks for one -- it is losing
/// the CPU, and it must still be able to read its own TCB -- then
/// [`release_added_task`] frees what `tc_MemEntry` holds and switches
/// to the next ready task.
fn rem_current_added_task<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    run_switch_hook_then(ctx, release_added_task)
}

/// The rest of [`rem_current_added_task`]: frees every `MemList` on the
/// exiting task's `tc_MemEntry` (the TCB and stack this task is running
/// on, for a `CreateTask` task -- nothing of it is read afterwards, and
/// no guest code runs on the freed stack, since the switch below leaves
/// it for good), abandons its pending timer requests (see
/// [`PendingTimer::owner_task`]), then hands the CPU to the next ready
/// task ([`leave_ended_task`], as [`release_exited_task`] does).
fn release_added_task<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let mem_lists =
        mem_entry_lists(ctx.mem, task).map_err(|message| DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -288,
            handler_name: "RemTask".to_string(),
            message,
        })?;
    ctx.timers.remove_owned_by(task);
    ctx.bsdsocket.forget_task(task);
    ctx.tasks.forget_current();
    for list in mem_lists {
        crate::execmem::free_entry_impl(ctx, list)?;
    }
    leave_ended_task(ctx)
}

/// `exec.library`'s `StackSwap` (LVO -732): `A0` = pointer to a guest
/// `struct StackSwapStruct`. See the module docs' "`StackSwap`" section
/// for the full explanation, including why this handler pushes the
/// return address onto the new stack instead of just swapping `A7`.
fn stack_swap_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let struct_ptr = ctx.cpu.address_register(AddressRegister(0));
    let task = ctx.current_task;

    // A7 still points at the return address the guest's own `jsr`
    // pushed onto the *old* stack: Runtime::run's generic post-dispatch
    // `rts` hasn't run yet (it always runs after the handler returns),
    // so this is exactly the value a real CPU's SP would hold at this
    // point too.
    let old_sp = ctx.cpu.address_register(AddressRegister(7));
    let return_addr = ctx.mem.read_u32(old_sp);

    let new_lower = ctx.mem.read_u32(struct_ptr + STK_LOWER);
    let new_upper = ctx.mem.read_u32(struct_ptr + STK_UPPER);
    let new_pointer = ctx.mem.read_u32(struct_ptr + STK_POINTER);

    // A corrupted or never-initialized StackSwapStruct (a guest bug,
    // not this runtime's) would otherwise run on silently -- A7 lands
    // on garbage, the generic post-dispatch `rts` above pops whatever
    // happens to be there, and the failure that eventually surfaces
    // (an UnknownCall at a nonsense pc, or EmptyContinuationStack) is
    // far removed from this call site and much more confusing to
    // debug than the actual cause. Fail loudly here instead, the same
    // posture every other malformed-input check in this module takes.
    if new_lower > new_upper {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -732,
            handler_name: "StackSwap".to_string(),
            message: format!(
                "StackSwap({struct_ptr:#010x}): stk_Lower {new_lower:#010x} > stk_Upper \
                 {new_upper:#010x} -- an invalid or uninitialized StackSwapStruct"
            ),
        });
    }
    if new_pointer < new_lower || new_pointer > new_upper {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -732,
            handler_name: "StackSwap".to_string(),
            message: format!(
                "StackSwap({struct_ptr:#010x}): stk_Pointer {new_pointer:#010x} is outside \
                 [stk_Lower {new_lower:#010x}, stk_Upper {new_upper:#010x}] -- an invalid or \
                 uninitialized StackSwapStruct"
            ),
        });
    }
    if new_pointer - new_lower < 4 {
        return Err(DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -732,
            handler_name: "StackSwap".to_string(),
            message: format!(
                "StackSwap({struct_ptr:#010x}): stk_Pointer {new_pointer:#010x} leaves no room \
                 above stk_Lower {new_lower:#010x} for the return address this call needs to \
                 push -- the new stack is already full"
            ),
        });
    }

    let old_lower = ctx.mem.read_u32(task + TC_SPLOWER);
    let old_upper = ctx.mem.read_u32(task + TC_SPUPPER);

    // The struct now holds the *old* stack -- calling StackSwap again
    // with the same struct swaps back, matching real StackSwap's
    // documented contract. Every `stk_Pointer`/`new_pointer` this
    // handler ever reads or writes is kept in "nothing pending" form
    // (the same convention the guest itself uses when it first hands
    // StackSwap a fresh stack's plain top address): `old_sp + 4`, not
    // `old_sp` -- `old_sp` still addresses the *just-popped* return-
    // address slot (its content is stale, not logically part of the
    // stack anymore), so saving the unadjusted value would leave that
    // stale word behind for a *later* swap-back to misread as if it
    // were still a pending return address (this was, in fact, a real
    // bug caught by this module's own `stack_swap_switches_stack_*`
    // test before the `+ 4` was added). Adjusted so both halves of a
    // swap round-trip and the caller-supplied initial `stk_Pointer`
    // (an empty stack's plain top address) all agree on the same
    // "nothing pending" invariant.
    ctx.mem.write_u32(struct_ptr + STK_LOWER, old_lower);
    ctx.mem.write_u32(struct_ptr + STK_UPPER, old_upper);
    ctx.mem
        .write_u32(struct_ptr + STK_POINTER, old_sp.wrapping_add(4));

    ctx.mem.write_u32(task + TC_SPLOWER, new_lower);
    ctx.mem.write_u32(task + TC_SPUPPER, new_upper);

    // Push the saved return address onto the new stack and point A7 at
    // it, so Runtime::run's generic post-dispatch `rts` (which pops
    // whatever word A7 addresses once this handler returns) lands the
    // guest back at its caller -- now running on the new stack, with A7
    // ending up equal to new_pointer after that pop, exactly matching
    // real StackSwap's visible effect. `new_pointer` is always in
    // "nothing pending" form (see above), so unconditionally
    // decrementing by 4 before writing is correct whether this is a
    // fresh caller-supplied stack or one a previous StackSwap call left
    // behind.
    let new_sp = new_pointer.wrapping_sub(4);
    ctx.mem.write_u32(new_sp, return_addr);
    ctx.cpu.set_address_register(AddressRegister(7), new_sp);

    // Tell the sanitizer's shadow map about the switch, if one is
    // active (`--sanitize`). This has to be `new_sp` -- the *post-push*
    // A7, not `new_pointer` (the "nothing pending" value read from the
    // struct) -- because `new_sp` is where the live stack pointer
    // actually ends up and what every subsequent instruction will be
    // checked against; passing `new_pointer` instead would poison
    // `[new_lower, new_pointer)` as BelowStackPointer, which includes
    // `new_sp` itself -- the very slot this handler just wrote the real,
    // live return address into. The generic post-dispatch `rts` (see
    // this module's `StackSwap` doc) reads that slot before this
    // function's caller ever gets a chance to run another
    // update_stack_pointer call, so poisoning it here would report a
    // false "invalid read (below stack pointer)" on volamos's own
    // bookkeeping, for every single StackSwap call. Using
    // `reset_stack_tracking` (rather than plumbing this through the
    // generic per-instruction `update_stack_pointer` path) matters too:
    // see that method's doc for why a StackSwap needs eager,
    // handler-driven cleanup instead of waiting for the run loop to
    // eventually notice the SP left the old region.
    if let Some(shadow) = ctx.mem.shadow_mut() {
        shadow.reset_stack_tracking(new_lower, new_upper, new_sp);
    }

    Ok(())
}

/// `ExecBase.SysFlags`'s `SFB_SAR` bit (bit 15, `0x8000`) -- "Stop And
/// Reschedule". Real `sched_yield()` on Amiga (`Forbid(); SysBase->
/// SysFlags |= SFB_SAR; Permit();`) sets this directly in guest memory
/// (not through any library call) between a no-op `Forbid` and the
/// `Permit` that follows; [`permit_handler`] is what actually notices
/// it (issue #121).
const SFB_SAR: u16 = 1 << 15;

/// `exec.library`'s `Forbid` (LVO -132, no args, no return value): real
/// `Forbid` disables task switching until a matching `Permit`,
/// protecting a critical section (e.g. walking a shared list) from
/// being preempted mid-scan. Found missing running the real Workbench
/// 3.1.4 `C:/Avail` binary, which calls `Forbid` before walking exec's
/// memory-pool list and `Permit` after.
///
/// This runtime switches tasks at a handler's own request and, since
/// issue #461, when a timer deadline or the quantum ends while the
/// running task spins (see `crate::taskswitch`'s module doc). Both
/// honour `Forbid`: it keeps a real per-task nest count
/// ([`crate::taskswitch::TaskScheduler::enter_forbid`], issue #262) so
/// that a `SetTaskPri`-triggered reschedule, `Permit`'s own `SFB_SAR`
/// yield and a deferred preemption wait for the outermost `Permit` the
/// way real exec's do.
///
/// The count is mirrored into the guest-visible `ExecBase.TDNestCnt` (and
/// `Disable`'s into `IDNestCnt`, see [`disable_handler`]) after every call
/// ([`crate::dispatch::sync_nest_counts`], issue #615): `ixemul`'s `setrun()`
/// reads them to decide whether it may force a task switch. A task's own
/// `tc_TDNestCnt`/`tc_IDNestCnt` are written only for a `tc_Launch` hook
/// ([`crate::execlaunch`]).
fn forbid_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.tasks.enter_forbid();
    // The idiom for walking `ExecBase.MemList` is Forbid()..Permit():
    // bring the MemHeader chunk chains up to date first (a no-op unless
    // the free list changed -- see `GuestHeap::sync_memlist`).
    ctx.heap.sync_memlist(&mut *ctx.mem);
    Ok(())
}

/// `exec.library`'s `Permit` (LVO -138, no args, no return value). See
/// [`forbid_handler`] for the nest count this unwinds.
///
/// Only the *outermost* `Permit` acts on anything, as in real exec.
/// Issue #121's one use of it is real `sched_yield()`'s `SFB_SAR` trick
/// (see [`SFB_SAR`]'s doc): if the guest has set that bit in
/// `ExecBase->SysFlags`, this clears it (real hardware consumes the
/// request, it doesn't stay set) and requests a yield -- see
/// `crate::taskswitch::TaskScheduler::request_yield`'s doc for why this
/// only *requests* one rather than switching immediately. Inside a
/// nested `Forbid` the bit is left set for the outermost `Permit` to
/// find. A deferred `SetTaskPri` reschedule (issue #262) needs no
/// action here: it is picked up by the generic post-dispatch epilogue
/// right after this handler, now that the count is back to zero.
fn permit_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    permit(ctx);
    Ok(())
}

/// What [`permit_handler`] does, for the runtime's own `Forbid`ed windows
/// to end with: the vectors `exec` itself calls with task switching off
/// (`crate::execlib`'s [`crate::execlib::trampoline_forbidden`]).
pub(crate) fn permit<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    if !ctx.tasks.leave_forbid() {
        return;
    }
    let sys_flags_addr =
        crate::dispatch::EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_SYSFLAGS_OFFSET;
    let sys_flags = ctx.mem.read_u16(sys_flags_addr);
    if sys_flags & SFB_SAR != 0 {
        ctx.mem.write_u16(sys_flags_addr, sys_flags & !SFB_SAR);
        ctx.tasks.request_yield();
    }
}

/// `exec.library`'s `Disable`/`Enable` (LVO -120/-126, no args, no
/// return value): real `Disable` masks all hardware interrupts (down to
/// but not including NMI) until a matching `Enable`, protecting a
/// critical section from being interrupted at the hardware level rather
/// than just from being task-switched away from (that's `Forbid`/
/// `Permit`, just above). This runtime has no interrupt sources at all
/// -- there's no timer tick, no hardware, nothing async that could ever
/// fire during a "disabled" window -- so exactly the same reasoning that
/// makes `Forbid`/`Permit` no-ops applies here: both are true no-ops.
/// Found missing running the real 1998 `LawBreaker` binary (37.72),
/// which calls `Disable` immediately after `Forbid`.
///
/// Deliberately *not* maintaining `ExecBase.IDNestCnt` (real NDK
/// `exec/execbase.h` offset 0x126, a signed byte, `-1` meaning "not
/// nested", incremented per `Disable` and decremented per `Enable`)
/// despite that field existing at a real, reserved offset in this
/// runtime's `ExecBase` layout (see
/// [`crate::dispatch::EXEC_BASE_ATTNFLAGS_OFFSET`]'s doc, which derives
/// `IDNestCnt`/`TDNestCnt`'s offsets as part of the same field-by-field
/// walk). The tempting argument for maintaining it is that a guest
/// reading `SysBase->IDNestCnt` directly (rather than calling `Disable`/
/// `Enable`) would see something coherent instead of a stuck `0`.
/// Rejected: `Forbid`/`Permit` don't mirror their own nest count into
/// the exactly parallel `TDNestCnt` either (see [`forbid_handler`]), and
/// giving `Disable`/`Enable` a guest-visible counter while their sibling
/// pair keeps its count host-side would be an inconsistency with no
/// real payoff. A guest that inspects the field directly instead of
/// trusting `Disable`/`Enable`'s return contract is already relying on
/// behavior this API-level runtime doesn't promise.
///
/// The one interrupt this runtime does deliver is a software interrupt
/// (`Cause`, or a message to a `PA_SOFTINT` port), and `Disable` holds
/// those back until the matching `Enable`, as real Kickstart 3.1 does
/// (checked under Copperline, issue #463): so the nest count is kept,
/// host-side, in [`crate::execint::SoftInts`], and the pending ones run
/// as the outermost `Enable` returns.
fn disable_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    // Disable() is the other way to freeze the system before walking
    // `ExecBase.MemList`; see `forbid_handler`.
    ctx.heap.sync_memlist(&mut *ctx.mem);
    ctx.tasks.softints.disable();
    Ok(())
}

/// See [`disable_handler`]. An unbalanced `Enable` is ignored, as the
/// count can't go below "enabled".
fn enable_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.tasks.softints.enable();
    Ok(())
}

use crate::execio::{BeginIo, DeviceDriver, IoCall, WaitStep};
pub(crate) use crate::execio::{
    IO_COMMAND_OFFSET, IO_DEVICE_OFFSET, IO_ERROR_OFFSET, IO_FLAGS_OFFSET, IO_UNIT_OFFSET,
    IOERR_ABORTED, IOERR_NOCMD, IOF_QUICK,
};

/// `struct timerequest.tr_time` (a `struct timeval`: `tv_secs`/
/// `tv_micro`, both `ULONG`) sits right after the 32-byte `IORequest`.
const TR_TIME_SECS_OFFSET: u32 = 32;
const TR_TIME_MICRO_OFFSET: u32 = 36;

/// `devices/timer.h`'s unit numbers (`UNIT_VBLANK` is 1 and, like
/// `UNIT_MICROHZ`, takes a plain duration, so it needs no name here).
/// `tr_time` means something different for the other three (see
/// [`timer_wait`]); the NDK 3.2 `timer.device` autodoc describes them,
/// and codewiz's issue #296 measured them on Kickstart 47.115.
const UNIT_MICROHZ: u32 = 0;
const UNIT_ECLOCK: u32 = 2;
const UNIT_WAITUNTIL: u32 = 3;
const UNIT_WAITECLOCK: u32 = 4;

/// What `OpenDevice("timer.device", unit, ..)` stores in `io_Unit`, so a
/// request copied from the opened one (the usual way to make several)
/// still says which unit it is for. Real `io_Unit` is a pointer to the
/// device's own unit structure and no guest reads through it, so this is
/// just a distinct non-`NULL` value (unit 0 is not `NULL` on a real
/// machine either), placed inside the timer device's own base so it is
/// never another allocation's address.
fn timer_unit_token(unit: u32) -> u32 {
    TIMER_DEVICE_BASE + 4 * (unit + 1)
}

/// The unit a timer request is for, from its `io_Unit`. A request whose
/// `io_Unit` is not one of [`timer_unit_token`]'s (never opened through
/// `OpenDevice`, or a unit outside 0..=4, which is still accepted) is
/// taken as `UNIT_MICROHZ`, as every request was before issue #296.
fn timer_unit_of(mem: &dyn AddressSpace, ioreq: u32) -> u32 {
    let unit_ptr = mem.read_u32(ioreq + IO_UNIT_OFFSET);
    (UNIT_MICROHZ..=UNIT_WAITECLOCK)
        .find(|&unit| timer_unit_token(unit) == unit_ptr)
        .unwrap_or(UNIT_MICROHZ)
}

/// How long a `TR_ADDREQUEST` of `unit` waits, from what its `tr_time`
/// (`secs`, `micro`) holds for that unit (issue #296, hardware-checked on
/// Kickstart 47.115 by the reporter):
///
/// - `UNIT_MICROHZ`/`UNIT_VBLANK` (0 and 1): the time to wait.
/// - `UNIT_ECLOCK`: E-clock ticks to wait, as a `struct EClockVal`
///   (`tv_secs` = `ev_hi`, `tv_micro` = `ev_lo`), at [`ECLOCK_PAL_HZ`].
/// - `UNIT_WAITUNTIL`: the system time to wait for, on the clock
///   `GetSysTime` reads (`now_time`).
/// - `UNIT_WAITECLOCK`: the E-clock counter value to wait for, against
///   what `ReadEClock` would read now (`now_eclock`).
///
/// A time already past is no wait: the request comes back at once. The
/// clocks are closures because only the two absolute units read one, and
/// every `TR_ADDREQUEST` (a `sleep_for` loop's, say) comes through here.
///
/// Under `--clock-mhz` the E-clock counter is the emulated one, which
/// only advances while the guest executes, but the wait itself is host
/// time (as `Delay`'s is): a `UNIT_WAITECLOCK` request completes after
/// the host time its target is ahead by, and the emulated counter need
/// not have reached the target by then.
fn timer_wait(
    unit: u32,
    secs: u32,
    micro: u32,
    now_time: impl FnOnce() -> (u32, u32),
    now_eclock: impl FnOnce() -> u64,
) -> std::time::Duration {
    let eclock_ticks = (u64::from(secs) << 32) | u64::from(micro);
    match unit {
        UNIT_ECLOCK => eclock_duration(eclock_ticks),
        UNIT_WAITUNTIL => {
            let target = u64::from(secs) * 1_000_000 + u64::from(micro);
            let (now_secs, now_micro) = now_time();
            let now = u64::from(now_secs) * 1_000_000 + u64::from(now_micro);
            std::time::Duration::from_micros(target.saturating_sub(now))
        }
        UNIT_WAITECLOCK => eclock_duration(eclock_ticks.saturating_sub(now_eclock())),
        _ => timeval_duration(secs, micro),
    }
}

/// `ticks` E-clock ticks as a duration (`ticks / `[`ECLOCK_PAL_HZ`]).
fn eclock_duration(ticks: u64) -> std::time::Duration {
    let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(ECLOCK_PAL_HZ);
    std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// How long the `TR_ADDREQUEST` at `ioreq` waits, given its unit.
fn timer_request_duration<C: Cpu>(
    cpu: &C,
    mem: &dyn AddressSpace,
    ioreq: u32,
) -> std::time::Duration {
    let (secs, micro) = read_timeval(mem, ioreq + TR_TIME_SECS_OFFSET);
    timer_wait(
        timer_unit_of(mem, ioreq),
        secs,
        micro,
        host_time_secs_micro,
        || eclock_ticks_now(cpu),
    )
}

/// `timer.device`'s three documented commands (`devices/timer.h`,
/// numerically `CMD_NONSTD` (9) + 0/1/2 -- confirmed against the
/// AmiBlitz3 `timer.ab3`/`io.ab3` includes, the RKRM Devices book's own
/// "Timer Device" chapter doesn't give literal numbers).
const TR_ADDREQUEST: u16 = 9;
const TR_GETSYSTIME: u16 = 10;
const TR_SETSYSTIME: u16 = 11;

/// The E-Clock's count rate in ticks per second, as [`ReadEClock`]
/// reports in `D0`: 709379 Hz on a PAL machine (the system master clock
/// divided by 10), the rate every real PAL Amiga reports and the value
/// this runtime's fixed PAL-like identity uses.
pub(crate) const ECLOCK_PAL_HZ: u32 = 709_379;

/// `timer.device`'s `Open` (through exec's `OpenDevice`, see
/// [`crate::execio`]): `io_Device` = the real [`TIMER_DEVICE_BASE`],
/// whose jump table backs the RKRM-documented `TimerBase = io_Device`
/// library-call idiom (see that constant's doc), and `io_Unit` = the
/// unit's token ([`timer_unit_token`]). Always succeeds: a unit above 4
/// still opens and acts as `UNIT_MICROHZ`, its token replacing whatever
/// an earlier open of this request left.
///
/// `timer.device` was the first device to open: the real Workbench 3.1.4
/// `C:/Date` opens it unconditionally at startup, and the real `PhxAss`
/// treats a failed open as fatal ("Can't open timer.device (Init).").
/// Its semantics (wall clock + sleep) are fully host-implementable.
fn timer_open<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    unit: u32,
    _flags: u32,
) -> Result<i8, DispatchError> {
    let unit = if unit <= UNIT_WAITECLOCK {
        unit
    } else {
        UNIT_MICROHZ
    };
    ctx.mem
        .write_u32(ioreq + IO_DEVICE_OFFSET, TIMER_DEVICE_BASE);
    ctx.mem
        .write_u32(ioreq + IO_UNIT_OFFSET, timer_unit_token(unit));
    Ok(0)
}

/// `timer.device`'s `Close`: nothing to release (no open counts are
/// kept, as `CloseLibrary` keeps none for the ROM libraries).
fn timer_close<C: Cpu>(_ctx: &mut HandlerContext<'_, C>, _ioreq: u32) -> Result<(), DispatchError> {
    Ok(())
}

/// `timer.device` as a [`crate::execio`] device: [`timer_begin_io`],
/// [`timer_abort_io`] and [`timer_wait_io`] behind its standard vectors.
fn timer_driver<C: Cpu + 'static>() -> DeviceDriver<C> {
    DeviceDriver {
        name: "timer.device",
        base: TIMER_DEVICE_BASE,
        open: timer_open::<C>,
        close: timer_close::<C>,
        begin_io: timer_begin_io::<C>,
        abort_io: timer_abort_io::<C>,
        wait_io: timer_wait_io::<C>,
    }
}

/// Tracks `TR_ADDREQUEST` requests sent without `IOF_QUICK` (`SendIO`, or
/// amiga.lib `BeginIO` with `io_Flags` 0; see [`timer_begin_io`]) which
/// haven't reached their deadline yet (issue #237, sub-problem #2), and
/// every task's `Delay` deadline. A quick request (`DoIO`) suspends only
/// its caller until its deadline, as `Delay` does, through a `Delay`
/// entry here rather than a request entry -- but `SendIO` must
/// return immediately, matching its documented
/// asynchronous contract, which real pthread/newlib condvar-with-
/// timeout code genuinely relies on: it `SendIO`s a `timerequest`, then
/// `Wait()`s on a mask combining the condvar's signal with the timer's
/// own reply port's signal bit, expecting *either* to wake it. A
/// timer that only ever completes via a blocking `std::thread::sleep`
/// inside the trap handler that sent it defeats that entirely -- this
/// single-threaded runtime can't run anything else (e.g. whatever
/// would eventually set the condvar) while that sleep blocks, so the
/// combined `Wait()` would still only ever see the timer's own bit,
/// defeating the whole point of racing the two.
///
/// Since this runtime has no real wall-clock-driven background thread
/// (it only ever makes progress when the guest CPU traps into a
/// library call), completion is checked lazily, at the same two
/// seams [`fold_pending_host_break`] already uses to fold in another
/// asynchronous-ish event (`Wait`/`CheckSignal`): [`Self::fire_due`]
/// fires anything whose deadline has genuinely passed. The remaining
/// case -- every task blocked, nothing left that could ever make
/// progress except a still-pending timer -- is exactly what
/// [`Self::fire_earliest`] is for; see [`wait_handler`]'s retry loop.
pub struct PendingTimers {
    /// What deadlines are measured against and what waiting spends:
    /// [`crate::runclock`].
    clock: crate::runclock::RunClock,
    entries: Vec<PendingTimer>,
    /// Tasks blocked in `WaitIO` (or `DoIO`'s wait) on any device's
    /// request, by the request they wait on (issue #295; issue #461 for
    /// other devices, see `crate::execio`'s "Blocking inside a call").
    io_waiters: std::collections::HashMap<u32, u32>,
}

/// What firing a [`PendingTimer`] actually does -- a real guest
/// `TR_ADDREQUEST` (completed via `ReplyMsg`, [`complete_timer_request`]),
/// or (issue #254) a `Delay`-blocked task's own deadline, which has no
/// guest-visible I/O struct to complete -- just a task to wake
/// (`TaskScheduler::wake_task`). Sharing one `Vec` sorted by deadline
/// means `fire_due`/`fire_earliest` naturally interleave both kinds
/// correctly relative to each other, which is the whole point: a real
/// pending timer request must still complete on time even while some
/// *other* task is blocked in `Delay`, and a `Delay`'s own deadline
/// must still be considered by another task's `Wait`-driven
/// `fire_due`/`fire_earliest` call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TimerCompletion {
    Request(u32),
    Delay(u32),
}

struct PendingTimer {
    completion: TimerCompletion,
    deadline: std::time::Instant,
    /// Only ever set for a [`TimerCompletion::Delay`] entry: its
    /// deadline has passed and the delaying task has already been
    /// woken, but the entry itself is deliberately kept until that
    /// task's own `delay_handler` re-trap retires it with
    /// [`PendingTimers::remove_delay`].
    ///
    /// A `Delay` entry does two jobs at once -- it's the wake event
    /// *and* the deadline memo [`PendingTimers::delay_deadline`] hands
    /// back on every re-trap (see its doc for why the re-trap model
    /// has nothing else durable to recognize a re-entry by). Removing
    /// it at the moment it fires, the way a completed
    /// [`TimerCompletion::Request`] is removed, destroys the memo too:
    /// the woken task re-enters `delay_handler`, finds no entry, and
    /// registers `now + the full original duration` all over again --
    /// so its `Delay` never returns as long as anything keeps waking
    /// it (issue #262: a child's `Delay(10)` restarted forever while
    /// the main task polled with `Delay(1)`, because each of the main
    /// task's own blocking waits fired the child's elapsed entry).
    ///
    /// Keeping the entry fixes that, but it must then be invisible to
    /// every later scan -- [`PendingTimers::fire_due`] would otherwise
    /// re-wake the same task on every call, and
    /// [`PendingTimers::fire_earliest_impl`] would pick this
    /// already-elapsed entry as "the earliest thing that could still
    /// make progress" forever, reporting progress to its callers'
    /// retry loops without any being made.
    elapsed: bool,
    /// The task that owns this entry -- `SendIO`'s caller for a
    /// `Request`, or the delaying task itself for a `Delay` -- used to
    /// drop it without completing it if that task exits (falls off its
    /// `NP_Entry`) while it's still pending, matching real
    /// `timer.device` abandoning in-flight requests when their owning
    /// process dies. Without this, a since-removed, possibly-reused
    /// `ioreq` address would otherwise still fire and write through it
    /// (see [`complete_timer_request`]'s callers).
    owner_task: u32,
}

impl Default for PendingTimers {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingTimers {
    pub fn new() -> Self {
        Self {
            clock: crate::runclock::RunClock::host(),
            entries: Vec::new(),
            io_waiters: std::collections::HashMap::new(),
        }
    }

    /// Measures deadlines against `clock`, the CPU's own
    /// ([`crate::cpu::Cpu::run_clock`]).
    pub(crate) fn set_clock(&mut self, clock: crate::runclock::RunClock) {
        self.clock = clock;
    }

    /// Whether the run's clock is the emulated one (`--clock-mhz`).
    pub(crate) fn is_emulated(&self) -> bool {
        self.clock.is_emulated()
    }

    /// The time now on this run's clock ([`crate::runclock`]): what every
    /// deadline is compared with.
    pub(crate) fn now(&self) -> std::time::Instant {
        self.clock.now()
    }

    /// Waits until `deadline` on this run's clock: sleeps, or under
    /// `--clock-mhz` advances emulated time.
    pub(crate) fn sleep_until(&self, deadline: std::time::Instant) {
        self.clock.sleep_until(deadline);
    }

    /// Registers `ioreq` (a `TR_ADDREQUEST` request already past
    /// `SendIO`'s normal validation) as due at `deadline`, owned by
    /// `owner_task`. Replaces (not duplicates) any still-pending entry
    /// for the same `ioreq`: a guest re-`SendIO`ing a request it never
    /// `WaitIO`/`CheckIO`/`AbortIO`'d is a guest bug, but shouldn't
    /// leave two entries that would otherwise both complete and
    /// double-link the same message `Node` onto its reply port
    /// (`put_msg_impl`'s `AddTail`, called twice on one node, corrupts
    /// that list).
    fn push(&mut self, ioreq: u32, deadline: std::time::Instant, owner_task: u32) {
        self.remove(ioreq);
        self.entries.push(PendingTimer {
            completion: TimerCompletion::Request(ioreq),
            deadline,
            owner_task,
            elapsed: false,
        });
    }

    /// Returns `task`'s already-registered `Delay` deadline, or
    /// registers a fresh one (`now + duration`) and returns that.
    /// [`delay_handler`]'s first entry for a given `Delay` call must
    /// compute the deadline once and every subsequent re-trap (after
    /// blocking) must reuse that exact same deadline rather than
    /// restarting the clock -- the re-trap model re-enters
    /// `delay_handler` from scratch each time, with `D1` still holding
    /// the original tick count, so there is nothing else durable to
    /// recognize "this is a re-entry, not a fresh call" by.
    pub(crate) fn delay_deadline(
        &mut self,
        task: u32,
        duration: std::time::Duration,
    ) -> std::time::Instant {
        if let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.completion == TimerCompletion::Delay(task))
        {
            return entry.deadline;
        }
        let deadline = self.now() + duration;
        self.entries.push(PendingTimer {
            completion: TimerCompletion::Delay(task),
            deadline,
            owner_task: task,
            elapsed: false,
        });
        deadline
    }

    /// Whether `task` has a `Delay` entry: whether its current
    /// `Delay`, or synchronous `DoIO(TR_ADDREQUEST)`, is a re-trap
    /// after blocking rather than a fresh call.
    pub(crate) fn has_delay(&self, task: u32) -> bool {
        self.entries
            .iter()
            .any(|e| e.completion == TimerCompletion::Delay(task))
    }

    /// Removes `task`'s own `Delay` entry, if any, once its `Delay`
    /// call has genuinely finished (so a later, unrelated `Delay` call
    /// from the same task starts with a clean slate).
    pub(crate) fn remove_delay(&mut self, task: u32) {
        self.entries
            .retain(|e| e.completion != TimerCompletion::Delay(task));
    }

    /// Removes (without completing) every entry owned by `task` --
    /// real `timer.device` abandons a process's in-flight requests
    /// when it dies rather than delivering them into memory it no
    /// longer owns; a `Delay` entry is dropped the same way (nothing
    /// left to wake). Called from [`task_exit_stub_handler`].
    fn remove_owned_by(&mut self, task: u32) {
        self.entries.retain(|e| e.owner_task != task);
        self.io_waiters.remove(&task);
    }

    /// When the still-pending `ioreq` is due, or `None` if it isn't
    /// pending (never sent, already completed, or aborted).
    pub(crate) fn request_deadline(&self, ioreq: u32) -> Option<std::time::Instant> {
        self.entries
            .iter()
            .find(|e| e.completion == TimerCompletion::Request(ioreq))
            .map(|e| e.deadline)
    }

    /// Records that `task` is blocked in `WaitIO` on `ioreq`, so
    /// [`timer_abort_io`] can wake it and `WaitIO`'s re-entry knows it
    /// is finishing a wait rather than starting one (issue #295).
    pub(crate) fn set_waiter(&mut self, task: u32, ioreq: u32) {
        self.io_waiters.insert(task, ioreq);
    }

    /// Whether `task` is blocked in `WaitIO` on `ioreq`.
    pub(crate) fn is_waiting(&self, task: u32, ioreq: u32) -> bool {
        self.io_waiters.get(&task) == Some(&ioreq)
    }

    /// `task`'s `WaitIO` is over (or it never had one).
    pub(crate) fn clear_waiter(&mut self, task: u32) {
        self.io_waiters.remove(&task);
    }

    /// The tasks blocked in `WaitIO` on `ioreq`.
    fn waiters_of(&self, ioreq: u32) -> Vec<u32> {
        self.io_waiters
            .iter()
            .filter(|&(_, &waited_on)| waited_on == ioreq)
            .map(|(&task, _)| task)
            .collect()
    }

    /// Removes `ioreq` without completing it (real `AbortIO`'s
    /// contract: cancel, don't deliver). Returns whether it was
    /// actually still pending. `pub(crate)` rather than private: also
    /// called from `execmem::free_mem_handler` to drop a still-pending
    /// request whose backing memory is being freed out from under it
    /// (see that call site's doc).
    pub(crate) fn remove(&mut self, ioreq: u32) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|e| e.completion != TimerCompletion::Request(ioreq));
        self.entries.len() != before
    }

    /// Removes every pending request that lies in `[start, start + len)`
    /// without completing it: memory freed with a request still counting down
    /// in it, whether the block is the request or a larger structure holding
    /// one. Returns whether any was.
    pub(crate) fn remove_within(&mut self, start: u32, len: u32) -> bool {
        let end = u64::from(start) + u64::from(len.max(1));
        let before = self.entries.len();
        self.entries.retain(|e| match e.completion {
            TimerCompletion::Request(ioreq) => {
                !(u64::from(ioreq) >= u64::from(start) && u64::from(ioreq) < end)
            }
            _ => true,
        });
        self.entries.len() != before
    }

    /// Completes and removes `ioreq` right now, regardless of its
    /// deadline. [`timer_wait_io`] calls it once the request's own
    /// wait is over; a no-op if `ioreq` isn't (or is no longer) pending.
    fn complete_now<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
        ioreq: u32,
    ) {
        if self.remove(ioreq) {
            complete_timer_request(mem, tasks, ioreq);
        }
    }

    /// Completes and removes every entry whose deadline has already
    /// passed. Called at the same two points [`fold_pending_host_break`]
    /// already is (`Wait`, `CheckSignal`), and from [`delay_handler`]'s
    /// own loop -- the ordinary path for a timer (or another task's
    /// `Delay`) that genuinely elapsed while other guest code ran.
    pub(crate) fn fire_due<M: AddressSpace>(&mut self, mem: &mut M, tasks: &mut TaskScheduler) {
        let now = self.now();
        let mut due = Vec::new();
        for entry in &mut self.entries {
            if !entry.elapsed && entry.deadline <= now {
                entry.elapsed = true;
                due.push(entry.completion);
            }
        }
        // A fired `Delay` entry stays, flagged -- see [`PendingTimer::
        // elapsed`]'s doc. A completed `Request` goes, as always.
        self.entries
            .retain(|e| matches!(e.completion, TimerCompletion::Delay(_)) || !e.elapsed);
        for completion in due {
            Self::complete(mem, tasks, completion);
        }
    }

    /// Fires the single earliest-due pending entry -- [`wait_handler`]'s
    /// last resort when every task is blocked and a pending timer is
    /// the only event left that could ever unblock anything: in a
    /// single-process cooperative model, refusing to fire it eventually
    /// doesn't make the wait any more "real", it only turns an elapsed
    /// timer into a permanent deadlock. Returns whether anything was
    /// fired.
    ///
    /// Sleeps for real, synchronously, until the deadline first if it
    /// hasn't actually passed yet -- found missing by codewiz while
    /// testing #237's fixes: firing instantly regardless of the real
    /// deadline made a 0.3s timed wait measure 0.00s elapsed whenever
    /// nothing else was ever going to be `Ready` (the common case for
    /// a single pthread using a timed wait as a plain delay). This is
    /// safe here specifically *because* this is the last-resort path:
    /// by construction, nothing else could possibly make progress
    /// while this sleeps anyway (every other task is blocked, or there
    /// never was another task), which is also the only time `Delay`
    /// and a synchronous `DoIO` sleep the host for real
    /// ([`crate::dosdate::block_current_for`]).
    pub(crate) fn fire_earliest<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
    ) -> bool {
        self.fire_earliest_impl(mem, tasks, None)
    }

    /// As [`Self::fire_earliest`], but only fires if the earliest
    /// pending entry's deadline is at or before `bound` -- [`delay_handler`]'s
    /// own last-resort case (no other task runnable, but some *other*
    /// entry -- another task's real timer request, or another task's
    /// own `Delay` -- might legitimately be due before this task's own
    /// deadline, and firing it could make a task `Ready` to switch to
    /// instead of just sleeping blindly for the rest of this `Delay`).
    /// Returns `false` without sleeping or touching anything if the
    /// earliest entry is later than `bound` (including when there are
    /// no entries at all) -- `delay_handler` handles its own deadline
    /// directly rather than through this path.
    pub(crate) fn fire_earliest_bounded<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
        bound: std::time::Instant,
    ) -> bool {
        self.fire_earliest_impl(mem, tasks, Some(bound))
    }

    /// When the earliest still-pending entry other than `task`'s own
    /// `Delay` is due: what a `WaitSelect` that is the only task able to run
    /// must not sleep past (issue #651).
    pub(crate) fn earliest_deadline_but_delay_of(&self, task: u32) -> Option<std::time::Instant> {
        self.entries
            .iter()
            .filter(|e| !e.elapsed && e.completion != TimerCompletion::Delay(task))
            .map(|e| e.deadline)
            .min()
    }

    /// When the earliest still-pending entry is due -- also the run
    /// loop's preemption deadline (issue #461, `crate::cpu::StopReason::
    /// Preempted`).
    pub(crate) fn earliest_deadline(&self) -> Option<std::time::Instant> {
        self.entries
            .iter()
            .filter(|e| !e.elapsed)
            .map(|e| e.deadline)
            .min()
    }

    fn fire_earliest_impl<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
        bound: Option<std::time::Instant>,
    ) -> bool {
        let Some((idx, deadline)) = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.elapsed)
            .map(|(i, e)| (i, e.deadline))
            .min_by_key(|&(_, deadline)| deadline)
        else {
            return false;
        };
        if let Some(bound) = bound
            && deadline > bound
        {
            return false;
        }
        self.sleep_until(deadline);
        // A fired `Delay` entry stays, flagged -- see [`PendingTimer::
        // elapsed`]'s doc. A completed `Request` goes, as always.
        let completion = match self.entries[idx].completion {
            completion @ TimerCompletion::Delay(_) => {
                self.entries[idx].elapsed = true;
                completion
            }
            completion @ TimerCompletion::Request(_) => {
                self.entries.remove(idx);
                completion
            }
        };
        Self::complete(mem, tasks, completion);
        true
    }

    fn complete<M: AddressSpace>(
        mem: &mut M,
        tasks: &mut TaskScheduler,
        completion: TimerCompletion,
    ) {
        match completion {
            TimerCompletion::Request(ioreq) => complete_timer_request(mem, tasks, ioreq),
            TimerCompletion::Delay(task) => tasks.wake_task(task),
        }
    }
}

/// Finishes a `TR_ADDREQUEST` request exactly the way real
/// `timer.device` does: `io_Error` = 0 and the request replied onto its
/// own `mn_ReplyPort` ([`crate::execio::reply_io_request`], a real
/// `ReplyMsg`: the port's task is signalled and woken, or a `PA_SOFTINT`
/// port's interrupt `Cause`d). From the woken task's side, a completed
/// timer and a real `Signal()` are indistinguishable, which is the whole
/// point.
fn complete_timer_request<M: AddressSpace>(mem: &mut M, tasks: &mut TaskScheduler, ioreq: u32) {
    mem.write_u8(ioreq + IO_ERROR_OFFSET, 0);
    crate::execio::reply_io_request(mem, tasks, ioreq);
}

/// The commands that complete at once: `TR_GETSYSTIME` and
/// `TR_SETSYSTIME`, and `IOERR_NOCMD` for anything else.
/// `TR_ADDREQUEST` never gets here: [`timer_begin_io`] waits for it, or
/// queues it, and a host sleep here would stall every task.
fn run_io_request(mem: &mut dyn AddressSpace, ioreq: u32) -> i8 {
    let command = mem.read_u16(ioreq + IO_COMMAND_OFFSET);
    match command {
        TR_GETSYSTIME => {
            // tv_secs/tv_micro are both since the AmigaOS epoch
            // (1978-01-01) -- see host_time_secs_micro, shared with the
            // library-call GetSysTime vector.
            let (secs, micro) = host_time_secs_micro();
            mem.write_u32(ioreq + TR_TIME_SECS_OFFSET, secs);
            mem.write_u32(ioreq + TR_TIME_MICRO_OFFSET, micro);
            0
        }
        TR_SETSYSTIME => {
            // No separate virtual clock to set -- accept and no-op,
            // same "can't meaningfully change the host clock" stance
            // as this runtime takes elsewhere.
            0
        }
        _ => IOERR_NOCMD,
    }
}

/// `timer.device`'s `BeginIO` (exec's `DoIO`/`SendIO` and the `-30`
/// vector, see [`crate::execio`]).
///
/// `TR_GETSYSTIME`/`TR_SETSYSTIME` (and unknown commands, `IOERR_NOCMD`)
/// complete at once, in [`run_io_request`]; `crate::execio` replies them
/// to their port unless they were sent quick.
///
/// `TR_ADDREQUEST` through `DoIO` waits here for its time, keeping
/// `IOF_QUICK`: it suspends only the calling task, the way `Delay` does
/// ([`crate::dosdate::block_current_for`]), so the other tasks run until
/// its time is up -- to the microsecond, so a `sleep_for(100us)` loop
/// gives them the CPU too -- and no message is ever posted, as for any
/// quick request. A request already due when it starts (`{0, 0}`, which
/// code uses as a yield) still gives the other ready tasks a turn, as the
/// timer's reply does on real hardware. Real `timer.device` clears
/// `IOF_QUICK` and replies later, and `DoIO` then `WaitIO`s; completing it
/// in place is what the exec autodocs permit any device ("This function
/// first tries to complete the IO via the 'Quick I/O' mechanism", `DoIO`),
/// gives the caller the same wait, and leaves the reply port and its
/// signal bit untouched, as they always have been here.
///
/// Every other `TR_ADDREQUEST` -- `SendIO`, and amiga.lib `BeginIO` with
/// or without `IOF_QUICK` -- is asynchronous, as on real `timer.device`:
/// `IOF_QUICK` is cleared, the request is kept in [`PendingTimers`] and
/// completed -- replied -- once its deadline passes (issue #237; see that
/// type's doc for why it cannot just sleep), and `AbortIO` can cancel it.
/// A `BeginIO` caller that started a timeout this way must not find
/// itself asleep inside `BeginIO`.
fn timer_begin_io<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<BeginIo, DispatchError> {
    if ctx.mem.read_u16(ioreq + IO_COMMAND_OFFSET) != TR_ADDREQUEST {
        let error = run_io_request(ctx.mem, ioreq);
        ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, error as u8);
        return Ok(BeginIo::Done);
    }
    let duration = timer_request_duration(&*ctx.cpu, ctx.mem, ioreq);
    let flags = ctx.mem.read_u8(ioreq + IO_FLAGS_OFFSET);
    if flags & IOF_QUICK == 0 || !call.is_do_io() {
        // `begin_io` clears `IOF_QUICK` for the kept request.
        ctx.timers
            .push(ioreq, ctx.timers.now() + duration, ctx.current_task);
        return Ok(BeginIo::Pending);
    }
    let retrap = ctx.timers.has_delay(ctx.current_task);
    if crate::dosdate::block_current_for(ctx, duration) {
        return Ok(BeginIo::Blocked);
    }
    ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, 0);
    if !retrap {
        // Due at once, without blocking: still a turn for the others.
        ctx.tasks.request_yield();
    }
    Ok(BeginIo::Done)
}

/// How a task waits for a `TR_ADDREQUEST` it sent without `IOF_QUICK`
/// (`WaitIO`, issue #295): real `WaitIO` waits until the request has been
/// replied, so a program that sleeps with `SendIO(TR_ADDREQUEST)` +
/// `WaitIO()` really sleeps. This suspends only the calling task until
/// the request's own deadline, the way `DoIO` and `Delay` do (see
/// [`timer_begin_io`]), then completes it, so other tasks run meanwhile
/// and a single task doesn't need the port's signal to be woken. A task
/// blocked here is woken early if another task `AbortIO`s the request
/// ([`timer_abort_io`]). A request that isn't pending (never sent) needs
/// no wait.
fn timer_wait_io<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    _call: IoCall,
) -> Result<WaitStep, DispatchError> {
    let Some(deadline) = ctx.timers.request_deadline(ioreq) else {
        return Ok(WaitStep::Done { waited: false });
    };
    let remaining = deadline.saturating_duration_since(ctx.timers.now());
    if crate::dosdate::block_current_for(ctx, remaining) {
        return Ok(WaitStep::Blocked);
    }
    ctx.timers.complete_now(ctx.mem, ctx.tasks, ioreq);
    Ok(WaitStep::Done { waited: true })
}

/// `timer.device`'s `AbortIO` (exec's `AbortIO` and the `-36` vector).
/// `D0` = 0. A still-pending `TR_ADDREQUEST` is cancelled -- removed
/// from [`PendingTimers`] -- with `io_Error` = `IOERR_ABORTED`, and
/// replied to its port like any other finished request, as real
/// `timer.device` does (issue #295: the reply used to be skipped, so a
/// `GetMsg`/`Wait` loop never saw the aborted request); a task blocked in
/// `WaitIO` on it wakes now, not at the deadline the request will never
/// reach. Any other request has already completed, and is left alone
/// ("If a request has already completed when AbortIO() is called, no
/// action is taken", NDK 3.2 `exec.doc`).
fn timer_abort_io<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
) -> Result<u32, DispatchError> {
    if ctx.timers.remove(ioreq) {
        ctx.mem
            .write_u8(ioreq + IO_ERROR_OFFSET, IOERR_ABORTED as u8);
        crate::execio::reply_io_request(ctx.mem, ctx.tasks, ioreq);
        for task in ctx.timers.waiters_of(ioreq) {
            ctx.timers.remove_delay(task);
            ctx.tasks.wake_task(task);
        }
    }
    Ok(0)
}

/// The current wall-clock time as AmigaOS-epoch (1978-01-01) seconds
/// plus microseconds -- the value `GetSysTime`/`TR_GETSYSTIME` report,
/// per the RKRM Devices book's "Timer Device" chapter ("By convention,
/// it tells how many seconds have passed since midnight, January 1,
/// 1978"). Reads the same host clock as
/// [`crate::dosdate::now_as_datestamp`] -- in the host's *local* time,
/// as an Amiga clock reads (issue #287) -- but keeps the microseconds
/// instead of going through DateStamp's 1/50s ticks: `ReadEClock` is
/// built on this too, and programs time short intervals with it. Also
/// reused by `crate::intuition`'s `CurrentTime`, which is documented to
/// report exactly this same epoch/units.
pub(crate) fn host_time_secs_micro() -> (u32, u32) {
    let now = crate::dosdate::unix_now();
    // Local time, not UTC: an Amiga's clock has no time zone, so
    // everything that reads it -- this, DateStamp, ReadBattClock,
    // Intuition's CurrentTime -- must agree with the dates files carry
    // (issue #287). See crate::dosdate::unix_secs_to_amiga_local.
    let secs = crate::dosdate::unix_secs_to_amiga_local(now.as_secs() as i64);
    if secs < 0 {
        return (0, 0);
    }
    (secs as u32, now.subsec_micros())
}

/// The same host clock as [`host_time_secs_micro`] but **without** the
/// local-time offset, for `ReadEClock`'s counter.
///
/// `ReadEClock`'s documented contract is that only *differences*
/// between two readings mean anything, and that makes monotonicity the
/// property to protect: applying a local-time offset would move the
/// counter by an hour across a DST transition -- backwards, in autumn
/// -- so a guest subtracting two readings would get a wildly wrong or
/// negative interval. Keeping it on raw UTC-derived seconds also keeps
/// `localtime_r` (a lock and a TZ-database lookup) out of a counter
/// that benchmark loops read constantly. Found in review of issue
/// #287's local-time change.
pub(crate) fn host_monotonic_secs_micro() -> (u32, u32) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64 - crate::dosdate::UNIX_TO_AMIGA_EPOCH_DAYS * 86_400;
    if secs < 0 {
        return (0, 0);
    }
    (secs as u32, now.subsec_micros())
}

/// Reads a `struct timeval` (`tv_secs`/`tv_micro`, both `ULONG`) at
/// `addr`.
fn read_timeval(mem: &dyn AddressSpace, addr: u32) -> (u32, u32) {
    (mem.read_u32(addr), mem.read_u32(addr.wrapping_add(4)))
}

/// The time a `TR_ADDREQUEST` asks for, to the microsecond: rounding to
/// whole milliseconds would make a 900us wait return at once and a
/// 1900us one last 1ms.
fn timeval_duration(secs: u32, micro: u32) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(secs))
        + std::time::Duration::from_micros(u64::from(micro))
}

/// Writes a `struct timeval` at `addr`.
fn write_timeval(mem: &mut dyn AddressSpace, addr: u32, secs: u32, micro: u32) {
    mem.write_u32(addr, secs);
    mem.write_u32(addr.wrapping_add(4), micro);
}

/// `timer.device`'s `AddTime` (LVO -42: `A0` = destination `struct
/// timeval*`, `A1` = source). `*A0 += *A1`, microseconds carrying into
/// seconds, result stored back into `*A0` (no meaningful `D0`). One of
/// the time-arithmetic functions the RKRM documents calling as library
/// vectors off `TimerBase = io_Device` -- see
/// [`crate::dispatch::TIMER_DEVICE_BASE`].
fn add_time_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dest = ctx.cpu.address_register(AddressRegister(0));
    let src = ctx.cpu.address_register(AddressRegister(1));
    let (dsecs, dmicro) = read_timeval(ctx.mem, dest);
    let (ssecs, smicro) = read_timeval(ctx.mem, src);
    let mut micro = u64::from(dmicro) + u64::from(smicro);
    let secs_carry = (micro / 1_000_000) as u32;
    micro %= 1_000_000;
    let secs = dsecs.wrapping_add(ssecs).wrapping_add(secs_carry);
    write_timeval(ctx.mem, dest, secs, micro as u32);
    Ok(())
}

/// `timer.device`'s `SubTime` (LVO -48: `A0` = destination, `A1` =
/// source). `*A0 -= *A1`, borrowing from seconds, result stored back
/// into `*A0`. This exact call (`jsr -48(A6)` with `A6` fetched from
/// `io_Device`) is how the real `PhxAss` assembler computes its "N
/// lines in X sec" stats line -- the previously-unimplemented vector
/// behind the long-open `PcOutOfBounds`-after-Pass-2 crash.
fn sub_time_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dest = ctx.cpu.address_register(AddressRegister(0));
    let src = ctx.cpu.address_register(AddressRegister(1));
    let (dsecs, dmicro) = read_timeval(ctx.mem, dest);
    let (ssecs, smicro) = read_timeval(ctx.mem, src);
    let mut secs_diff = (dsecs as i64) - (ssecs as i64);
    let mut micro_diff = (dmicro as i64) - (smicro as i64);
    while micro_diff < 0 {
        secs_diff -= 1;
        micro_diff += 1_000_000;
    }
    write_timeval(ctx.mem, dest, secs_diff as u32, micro_diff as u32);
    Ok(())
}

/// `timer.device`'s `CmpTime` (LVO -54: `A0` = `dest`, `A1` = `src`).
/// `D0` = `0` if equal, `-1` if `*A0` is later than `*A1`, `+1` if
/// `*A0` is earlier -- the documented (inverted-looking) convention,
/// confirmed by the RKRM Devices chapter's own worked example ("-1 ...
/// means the first parameter has greater time value than second").
fn cmp_time_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dest = ctx.cpu.address_register(AddressRegister(0));
    let src = ctx.cpu.address_register(AddressRegister(1));
    let d = read_timeval(ctx.mem, dest);
    let s = read_timeval(ctx.mem, src);
    let result: i32 = match d.cmp(&s) {
        std::cmp::Ordering::Greater => -1,
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 0,
    };
    ctx.cpu.set_data_register(DataRegister(0), result as u32);
    Ok(())
}

/// `timer.device`'s `GetSysTime` (LVO -66: `A0` = destination `struct
/// timeval*`). Fills `*A0` with the current system time -- the direct
/// library-call form of `TR_GETSYSTIME` (V36+), same clock, same
/// AmigaOS-epoch convention (see [`host_time_secs_micro`]).
fn get_sys_time_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dest = ctx.cpu.address_register(AddressRegister(0));
    let (secs, micro) = host_time_secs_micro();
    write_timeval(ctx.mem, dest, secs, micro);
    Ok(())
}

/// `timer.device`'s `ReadEClock` (LVO -60: `A0` = destination `struct
/// EClockVal*`, `ev_hi`/`ev_lo` -- the upper and lower halves of the
/// 64-bit E-Clock register). `D0` = the E-Clock's count rate in ticks
/// per second ([`ECLOCK_PAL_HZ`]). The RKRM documents the register's
/// absolute value as having "no direct relationship to actual time" --
/// only *differences* between two readings, divided by the rate, are
/// meaningful -- so deriving the tick count from the same wall clock as
/// [`host_time_secs_micro`] (seconds-since-1978 at 709379 ticks/sec)
/// gives correct interval arithmetic, which is the only documented use.
///
/// That's the default. With `--clock-mhz` (issue #102, see
/// [`crate::backend::M68kCpu::set_clock_mhz`]) the *tick count* instead
/// comes from `ctx.cpu`'s accumulated emulated cycle count
/// ([`Cpu::emulated_cycles`]) divided by the configured clock rate
/// ([`Cpu::clock_hz`]) -- real emulated seconds, converted to
/// E-Clock-rate ticks the same way the host-clock path converts real
/// wall-clock seconds. The point is reproducible, host-load-independent
/// A/B benchmarking: two `ReadEClock` calls bracketing some guest work
/// now measure *emulated* elapsed time (derived from how many m68k
/// cycles the guest actually executed) rather than however long the
/// host machine happened to take, which varies with scheduling noise,
/// thermal throttling, whatever else is running, and so on.
///
/// **The rate reported in `D0` is always [`ECLOCK_PAL_HZ`], regardless
/// of `--clock-mhz`.** This is deliberate, not an oversight: on real
/// hardware the E-Clock is derived from the video/CIA timing chain, not
/// the CPU's own clock -- a PAL Amiga's E-Clock ticks at the same
/// 709,379 Hz whether it has a stock 68000 or an aftermarket
/// accelerator running many times faster, because the accelerator's
/// higher clock never touches the chipset's E-Clock source. So
/// `--clock-mhz` (which models a faster/slower *CPU*) has no business
/// changing the *rate value* a real program would read out of `D0` --
/// only the numerator (how much emulated time actually elapsed) is
/// meant to move. Reporting anything else in `D0` here would be a
/// self-inconsistent EClockVal: a caller that (correctly, per the RKRM)
/// divides an interval's tick delta by the rate in `D0` needs that rate
/// to be the same one the ticks were generated at.
fn read_eclock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let dest = ctx.cpu.address_register(AddressRegister(0));
    let ticks = eclock_ticks_now(&*ctx.cpu);
    ctx.mem.write_u32(dest, (ticks >> 32) as u32);
    ctx.mem.write_u32(dest.wrapping_add(4), ticks as u32);
    ctx.cpu.set_data_register(DataRegister(0), ECLOCK_PAL_HZ);
    Ok(())
}

/// The E-clock counter `ReadEClock` reports -- see [`read_eclock_handler`]
/// for where it comes from, with and without `--clock-mhz`. Also what a
/// `UNIT_WAITECLOCK` request is measured against.
pub(crate) fn eclock_ticks_now<C: Cpu>(cpu: &C) -> u64 {
    match cpu.clock_hz() {
        Some(clock_hz) => {
            let emulated_secs = cpu.emulated_cycles() as f64 / clock_hz;
            (emulated_secs * f64::from(ECLOCK_PAL_HZ)) as u64
        }
        None => {
            // Deliberately *not* host_time_secs_micro: this counter
            // exists for interval arithmetic (its absolute value is
            // meaningless, see `read_eclock_handler`'s doc), so it has to
            // be monotonic. Local time is neither -- a DST transition
            // moves it by an hour, and backwards in autumn, which
            // would make a guest's elapsed-time subtraction wildly
            // wrong or negative. It also keeps `localtime_r`'s lock
            // and TZ lookup out of a counter that CoreMark-style
            // benchmarks read in a tight loop.
            let (secs, micro) = host_monotonic_secs_micro();
            u64::from(secs) * u64::from(ECLOCK_PAL_HZ)
                + u64::from(micro) * u64::from(ECLOCK_PAL_HZ) / 1_000_000
        }
    }
}

/// `ColdReboot` (LVO -726, V36): resets the machine, and never returns. Here that
/// is the end of the whole run, every task included, as an exit with status 0:
/// the program did what it was written to do, and there is no boot to start
/// again (a harness that wants to know reads `outcome.reason` of
/// `--report-json`, `cold_reboot`). One line on stderr says so. Output is
/// flushed, files closed and an exit hook run as for any exit; the reset
/// capture vectors (`ColdCapture`, `CoolCapture`, `WarmCapture`) a program may
/// have installed are not run, as there is no ROM to run them from.
fn cold_reboot_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    eprintln!("volamos: ColdReboot called, stopping as a reset would");
    *ctx.cold_reboot = true;
    // To the exit stub, as if the program had returned with status 0: the
    // post-dispatch epilogue must not pop the caller's return address.
    ctx.cpu.set_data_register(DataRegister(0), 0);
    ctx.cpu.set_pc(crate::dispatch::EXIT_STUB_ADDR);
    ctx.continuations.skip_epilogue_once();
    Ok(())
}

/// Registers every implemented task/signal handler: `exec.library`'s
/// `FindTask`/`SetSignal`/`SetExcept`/`Wait`/`Signal`/`AllocSignal`/
/// `FreeSignal`/`StackSwap`/`Forbid`/`Permit`/`Disable`/`Enable`/
/// `AddTask`/`RemTask`, plus `dos.library`'s `CheckSignal` and
/// `CreateNewProc` (registered from here rather than `dosfile.rs`, so
/// that file needs no edits at all -- see the module docs), plus
/// `timer.device`: its library-style time functions
/// (`AddTime`/`SubTime`/`CmpTime`/`ReadEClock`/`GetSysTime`, registered
/// onto [`TIMER_DEVICE_BASE`] at their real device LVOs -- the six
/// standard device vectors `-6`..`-36` come first, so the extended
/// functions start at `-42`, order confirmed against AROS's own
/// `rom/timer/timer.conf` functionlist), and the device itself, added to
/// `devices` with those six vectors ([`crate::execio::register_device`]).
/// Called unconditionally from [`crate::dispatch::Runtime::new`].
pub fn register_exectask_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    devices: &mut crate::execio::DeviceRegistry<C>,
) {
    macro_rules! reg_exec {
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
    reg_exec!("FindTask", find_task_handler::<C>);
    reg_exec!("SetTaskPri", set_task_pri_handler::<C>);
    reg_exec!("Alert", alert_handler::<C>);
    reg_exec!("SetSignal", set_signal_handler::<C>);
    reg_exec!("SetExcept", set_except_handler::<C>);
    reg_exec!("Wait", wait_handler::<C>);
    reg_exec!("Signal", signal_handler::<C>);
    reg_exec!("AllocSignal", alloc_signal_handler::<C>);
    reg_exec!("FreeSignal", free_signal_handler::<C>);
    reg_exec!("AllocTrap", alloc_trap_handler::<C>);
    reg_exec!("FreeTrap", free_trap_handler::<C>);
    reg_exec!("StackSwap", stack_swap_handler::<C>);
    reg_exec!("AddTask", add_task_handler::<C>);
    reg_exec!("RemTask", rem_task_handler::<C>);
    reg_exec!("ColdReboot", cold_reboot_handler::<C>);
    reg_exec!("Forbid", forbid_handler::<C>);
    reg_exec!("Permit", permit_handler::<C>);
    reg_exec!("Disable", disable_handler::<C>);
    reg_exec!("Enable", enable_handler::<C>);

    macro_rules! reg_dos {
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
    reg_dos!("CheckSignal", check_signal_handler::<C>);
    reg_dos!("CreateNewProc", create_new_proc_handler::<C>);

    // timer.device's library-style vectors, at their real device LVOs
    // (see this function's doc comment). Registered directly by offset
    // rather than through a generated LVO table -- five well-known,
    // AROS-confirmed vectors don't warrant one.
    macro_rules! reg_timer {
        ($lvo:literal, $name:literal, $handler:expr) => {
            table.register(
                mem,
                TIMER_DEVICE_BASE,
                $lvo,
                "timer.device",
                $name,
                $handler,
            );
        };
    }
    reg_timer!(-42, "AddTime", add_time_handler::<C>);
    reg_timer!(-48, "SubTime", sub_time_handler::<C>);
    reg_timer!(-54, "CmpTime", cmp_time_handler::<C>);
    reg_timer!(-60, "ReadEClock", read_eclock_handler::<C>);
    reg_timer!(-66, "GetSysTime", get_sys_time_handler::<C>);

    // The six standard device vectors (-6..-36, BeginIO and AbortIO
    // among them) and exec's DoIO/SendIO/WaitIO/AbortIO dispatch.
    crate::execio::register_device(table, mem, devices, timer_driver::<C>());
}

#[cfg(test)]
#[allow(clippy::vec_init_then_push)]
mod tests {
    use super::*;

    /// The only test that touches the process-wide hook (issue #458).
    #[test]
    fn the_exit_hook_runs_once_with_the_status_the_process_will_exit_with() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        register_exit_hook(move |code| sink.lock().unwrap().push(code));
        run_exit_hook(143);
        run_exit_hook(1);
        assert_eq!(*seen.lock().unwrap(), [143], "taken by the first exit");

        // A lock another thread holds is not waited for: the exit must not
        // hang on it. (Same test: both use the one static.)
        let sink = std::sync::Arc::clone(&seen);
        register_exit_hook(move |code| sink.lock().unwrap().push(code));
        let guard = EXIT_HOOK.lock().unwrap_or_else(|e| e.into_inner());
        std::thread::scope(|scope| {
            scope.spawn(|| run_exit_hook(2));
        });
        drop(guard);
        assert_eq!(
            *seen.lock().unwrap(),
            [143],
            "nothing ran while it was held"
        );
        run_exit_hook(3);
        assert_eq!(
            *seen.lock().unwrap(),
            [143, 3],
            "and it is still registered"
        );
    }
    /// vbcc's startup NUL-terminates `cli_CommandName` in place, one byte past
    /// the name, so the buffer must be larger than the name; at exactly
    /// 1 + len the NUL fell on the first byte of the command line.
    #[test]
    fn cli_command_name_has_room_for_startup_code_to_terminate_it() {
        for name in ["ace".to_string(), "n".repeat(255)] {
            let mut mem = FlatMemory::new(0x2_0000);
            let mut heap = GuestHeap::new(0x1000, 0x1_0000);
            let task = create_current_task(&mut mem, &mut heap, 0x8000, 0x9000, &name, 0, 0, 0);
            let cli = crate::addr_from_bptr(mem.read_u32(task + PR_CLI_OFFSET));
            let at = crate::addr_from_bptr(mem.read_u32(cli + CLI_COMMAND_NAME_OFFSET));
            let extent = heap.extent_of_live_alloc(at).expect("a live allocation");
            let len = name.len() as u32;
            assert!(
                extent.user_size > 1 + len,
                "the length byte, {len} name bytes and the NUL, not {} bytes",
                extent.user_size
            );
            assert_eq!(mem.read_u8(at), len as u8, "BSTR length");
            assert_eq!(mem.read_u8(at + 1 + len), 0, "and a NUL after the name");
        }
    }

    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{EXIT_STUB_ADDR, Runtime, StartConfig, TraceEvent};
    use crate::memory::FlatMemory;
    use std::sync::Mutex;

    /// Serializes every test in this module that calls `Runtime::run`
    /// against [`PENDING_HOST_BREAK`] (a process-global `static`): the
    /// Rust test runner executes tests in parallel threads within one
    /// process, and `fold_pending_host_break` is an unconditional,
    /// unscoped `swap` against that one global flag on *every* dispatched
    /// trap -- so without serialization, one test setting the flag can
    /// have it folded away by a completely unrelated test's `Runtime::run`
    /// racing on another thread (observed: `pending_host_break_folds_into_wait`
    /// losing its own flag to a concurrent `signal_current_task_then_wait_
    /// returns_satisfied_subset`, and that same test spuriously gaining
    /// `SIGBREAKF_CTRL_C` from a concurrent break-setting test). Held for
    /// a locked test's *entire* body -- not just the moment it touches
    /// the flag -- with the flag cleared immediately after acquiring the
    /// lock, so a stray `true` set by a test that raced in just before
    /// the lock was acquired can't leak into the locked section.
    /// `unwrap_or_else` recovers from a poisoned lock (an earlier locked
    /// test panicking mid-section) instead of cascading that failure into
    /// every subsequent locked test.
    static HOST_BREAK_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Acquires [`HOST_BREAK_TEST_LOCK`] and clears
    /// [`PENDING_HOST_BREAK`]; every test below that calls `Runtime::run`
    /// holds the returned guard for its whole body (a `let _guard = ...`
    /// at the top of the test, dropped implicitly at the end of the
    /// function).
    fn lock_host_break() -> std::sync::MutexGuard<'static, ()> {
        let guard = HOST_BREAK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        PENDING_HOST_BREAK.store(false, Ordering::SeqCst);
        guard
    }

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

    /// `movea.l #EXEC_LIBRARY_BASE,a6` -- `Runtime::new` seeds A6 with
    /// `DOS_LIBRARY_BASE` (a Phase 1 compatibility shim), but these
    /// tests need A6 = `EXEC_LIBRARY_BASE` to call exec.library LVOs.
    fn movea_exec_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
        ]
    }

    /// `movea.l #DOS_LIBRARY_BASE,a6`, for dos.library calls
    /// (`CheckSignal`).
    fn movea_dos_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (DOS_LIBRARY_BASE >> 16) as u16,
            DOS_LIBRARY_BASE as u16,
        ]
    }

    /// `jsr <disp16>(a6)`.
    fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
        [0x4EAE, disp as u16]
    }

    const RTS: u16 = 0x4E75;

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

    /// Prepends the exec-base A6 fixup to `words`.
    fn exec_program(words: &[u16]) -> Runtime<M68kCpu> {
        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(words);
        runtime_with_program(&full)
    }

    /// Prepends the dos-base A6 fixup to `words`.
    fn dos_program(words: &[u16]) -> Runtime<M68kCpu> {
        let mut full = movea_dos_base_to_a6().to_vec();
        full.extend_from_slice(words);
        runtime_with_program(&full)
    }

    // --- SetTaskPri ---

    #[test]
    fn set_task_pri_returns_the_old_priority_sign_extended() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = 0 (NULL)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // FindTask(NULL) -> D0
        words.push(0x2240); // movea.l d0,a1
        words.push(0x70FB); // moveq #-5,d0
        words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(task, -5)
        words.push(0x7003); // moveq #3,d0
        words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(task, 3) -> D0 = -5
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -5, "the old priority, sign-extended");
        assert_eq!(
            rt.memory()
                .read_u8(rt.current_task() + crate::execlist::LN_PRI) as i8,
            3
        );
    }

    // --- AddTask / RemTask (issue #461) ---

    /// Sentinel immediate the child/finaliser snippets below use where
    /// the parent's task address goes; patched once `Runtime::new` has
    /// built the parent task (its address isn't knowable beforehand).
    const PARENT_TASK_SENTINEL: [u16; 2] = [0xDEAD, 0xBEEF];
    /// The handshake signal the children `Signal` their parent with.
    const JOIN_SIGNAL: [u16; 2] = [0x0001, 0x0000];

    /// What [`add_task_program`] laid out in guest memory.
    struct AddTaskLayout {
        /// The `struct Task` the program hands to `AddTask`: zeroed,
        /// with `tc_SPLower`/`tc_SPUpper`/`tc_SPReg` set up over
        /// `stack_lower..stack_upper`, as amiga.lib's `CreateTask`
        /// leaves it (its `tc_MemEntry` is left zeroed, though, so the
        /// finaliser has nothing to free: the heap-backed tests build
        /// that part themselves).
        tcb: u32,
        stack_upper: u32,
    }

    /// `Signal(<parent>, JOIN_SIGNAL)` with `A6` = ExecBase.
    fn signal_parent_words() -> Vec<u16> {
        let mut w = Vec::new();
        w.extend_from_slice(&movea_exec_base_to_a6());
        w.push(move_imm_to_a(1));
        w.extend_from_slice(&PARENT_TASK_SENTINEL);
        w.push(move_imm_to_d(0));
        w.extend_from_slice(&JOIN_SIGNAL);
        w.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        w
    }

    /// `*marker = value` (`A0` is scratch).
    fn write_marker_words(marker: u32, value: u16) -> Vec<u16> {
        vec![
            move_imm_to_a(0),
            (marker >> 16) as u16,
            marker as u16,
            move_imm_to_d(0),
            0,
            value,
            move_d0_to_a_indirect(0),
        ]
    }

    /// `Wait(mask)` with `A6` = ExecBase.
    fn wait_words(mask: [u16; 2]) -> Vec<u16> {
        let mut w = Vec::new();
        w.extend_from_slice(&movea_exec_base_to_a6());
        w.push(move_imm_to_d(0));
        w.extend_from_slice(&mask);
        w.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
        w
    }

    /// Builds a program whose main task calls `AddTask(tcb, child,
    /// finaliser)` -- `finaliser` is NULL when `final_code` is `None`
    /// -- then runs `parent_tail` (which ends in `rts`). `child` and
    /// `final_code` receive the marker's address and are placed after
    /// the parent's code. Returns the runtime, ready to run, with the
    /// parent's real task address patched over every
    /// [`PARENT_TASK_SENTINEL`].
    fn add_task_program(
        pri: i8,
        parent_tail: &dyn Fn(u32) -> Vec<u16>,
        child: &dyn Fn(u32) -> Vec<u16>,
        final_code: Option<&dyn Fn(u32) -> Vec<u16>>,
    ) -> (Runtime<M68kCpu>, AddTaskLayout) {
        let entry = TRAP_TABLE_END;
        // Guest memory past the code, inside `load_end` (so not the heap).
        let tcb = entry + 0x800;
        let marker = tcb + 0x80;
        let stack_lower = tcb + 0x100;
        let stack_upper = stack_lower + 0x400;
        let load_end = stack_upper + 0x10;

        // Parent: AddTask, then its tail. The child's and finaliser's
        // addresses depend on the parent's length, so build the tail
        // first to know it.
        let tail = parent_tail(marker);
        let mut parent = Vec::new();
        parent.extend_from_slice(&movea_exec_base_to_a6());
        parent.push(move_imm_to_a(1)); // A1 = tcb
        parent.push((tcb >> 16) as u16);
        parent.push(tcb as u16);
        let child_imm = parent.len();
        parent.push(move_imm_to_a(2)); // A2 = child (patched below)
        parent.push(0);
        parent.push(0);
        let final_imm = parent.len();
        parent.push(move_imm_to_a(3)); // A3 = finaliser or 0 (patched below)
        parent.push(0);
        parent.push(0);
        parent.extend_from_slice(&jsr_disp16_a6(-282)); // AddTask
        parent.extend_from_slice(&tail);

        let child_entry = entry + (parent.len() as u32) * 2;
        let child_words = child(marker);
        let final_entry = child_entry + (child_words.len() as u32) * 2;
        parent[child_imm + 1] = (child_entry >> 16) as u16;
        parent[child_imm + 2] = child_entry as u16;
        if final_code.is_some() {
            parent[final_imm + 1] = (final_entry >> 16) as u16;
            parent[final_imm + 2] = final_entry as u16;
        }

        let mut words = parent;
        words.extend_from_slice(&child_words);
        if let Some(final_code) = final_code {
            words.extend_from_slice(&final_code(marker));
        }
        assert!(
            entry + (words.len() as u32) * 2 < tcb,
            "code overlaps the TCB"
        );

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u8(tcb + crate::execlist::LN_PRI, pri as u8);
        mem.write_u32(tcb + TC_SPLOWER, stack_lower);
        mem.write_u32(tcb + TC_SPUPPER, stack_upper);
        mem.write_u32(tcb + TC_SPREG, stack_upper);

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
        let parent_task = rt.current_task();
        for i in 0..words.len().saturating_sub(1) {
            if words[i..i + 2] == PARENT_TASK_SENTINEL {
                rt.memory_mut()
                    .write_u32(entry + (i as u32) * 2, parent_task);
            }
        }
        (rt, AddTaskLayout { tcb, stack_upper })
    }

    /// The parent tail every handshake test uses: `Wait(JOIN_SIGNAL)`,
    /// then exit with the marker as the return code.
    fn wait_then_report_marker(marker: u32) -> Vec<u16> {
        let mut w = wait_words(JOIN_SIGNAL);
        w.push(move_imm_to_a(0));
        w.push((marker >> 16) as u16);
        w.push(marker as u16);
        w.push(move_a_indirect_to_d0(0));
        w.push(RTS); // -> EXIT_STUB_ADDR
        w
    }

    #[test]
    fn add_task_runs_the_task_which_signals_its_parent_461() {
        // devsoak's CreateTask handshake: the creator Wait()s for the new
        // task's Signal(). Before #461 AddTask scheduled nothing and that
        // Wait deadlocked. The child writes a marker only it knows, so
        // the exit code proves it ran -- on its own stack, before the
        // parent resumed -- and returning from its initial PC reaches
        // exec's default finaliser (finalPC NULL), which removes it.
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(
            0,
            &wait_then_report_marker,
            &|marker| {
                let mut w = write_marker_words(marker, 0x2A);
                w.extend_from_slice(&signal_parent_words());
                w.push(RTS); // -> the default finaliser
                w
            },
            None,
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x2A, "the child's marker");
        assert!(
            !rt.tasks().is_known(layout.tcb),
            "returning from the initial PC removed the task"
        );
        let mem = rt.memory();
        // AddTask wrote TS_READY; the task then ran, so the scheduler's list
        // sync marked it TS_RUN, which is what it holds after it ended.
        assert_eq!(
            mem.read_u8(layout.tcb + TC_STATE),
            crate::exectask::TS_RUN,
            "tc_State after the task ran"
        );
        assert_eq!(
            mem.read_u32(layout.tcb + TC_MEMENTRY + crate::execlist::LH_HEAD),
            layout.tcb + TC_MEMENTRY + crate::execlist::LH_TAIL,
            "a zeroed tc_MemEntry is NewList'ed by AddTask"
        );
        assert_eq!(
            mem.read_u32(layout.tcb + TC_TRAPCODE),
            crate::dispatch::DEFAULT_TRAP_CODE_ADDR,
            "a NULL tc_TrapCode gets ExecBase.TaskTrapCode"
        );
        assert_eq!(
            mem.read_u32(layout.stack_upper - 4),
            crate::dispatch::TASK_EXIT_STUB_ADDR,
            "finalPC NULL: the default finaliser is the outermost return address, at tc_SPReg"
        );
    }

    #[test]
    fn add_task_final_pc_runs_when_the_initial_code_returns_461() {
        // The autodoc: finalPC "is placed on the stack as if it were the
        // outermost return address". The initial code does nothing but
        // rts; the finaliser is what writes the marker, signals the
        // parent and RemTask(NULL)s.
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(
            0,
            &wait_then_report_marker,
            &|_| vec![RTS],
            Some(&|marker| {
                let mut w = write_marker_words(marker, 0x2B);
                w.extend_from_slice(&signal_parent_words());
                w.push(move_imm_to_a(1)); // A1 = NULL
                w.push(0);
                w.push(0);
                w.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask(NULL)
                w
            }),
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x2B, "the finaliser's marker");
        assert!(
            !rt.tasks().is_known(layout.tcb),
            "RemTask(NULL) removed the task"
        );
    }

    #[test]
    fn add_task_of_a_higher_priority_task_runs_it_before_the_caller_continues_461() {
        // "A reschedule will be run; the task with the highest priority
        // in the system will start to execute" -- the parent reads the
        // marker straight after AddTask, with no Wait: a priority-5
        // child has already run, a priority-0 one has not (no
        // preemption, equal priority never displaces the running task).
        let _guard = lock_host_break();
        let report_marker = |marker: u32| {
            vec![
                move_imm_to_a(0),
                (marker >> 16) as u16,
                marker as u16,
                move_a_indirect_to_d0(0),
                RTS,
            ]
        };
        let child = |marker: u32| {
            let mut w = write_marker_words(marker, 0x2C);
            w.push(RTS);
            w
        };
        for (pri, expected) in [(5, 0x2C), (0, 0)] {
            let (mut rt, _) = add_task_program(pri, &report_marker, &child, None);
            let mut out = Vec::new();
            let code = rt.run(&mut out, None).expect("run should succeed");
            assert_eq!(code, expected, "child priority {pri}");
        }
    }

    #[test]
    fn program_exit_with_an_added_task_still_alive_exits_normally_461() {
        // As with a CreateNewProc child: the run ends with the program,
        // and a task still blocked in Wait is abandoned, not an error.
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(
            0,
            &|_| {
                let mut w = wait_words(JOIN_SIGNAL);
                w.push(0x7007); // moveq #7,d0
                w.push(RTS);
                w
            },
            &|_| {
                let mut w = signal_parent_words();
                w.extend_from_slice(&wait_words([0x0002, 0x0000])); // never signalled
                w.push(RTS);
                w
            },
            None,
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 7);
        assert!(
            rt.tasks().is_known(layout.tcb),
            "still blocked when the program ended"
        );
    }

    #[test]
    fn add_task_without_a_usable_stack_fails_loudly_461() {
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(0, &|_| vec![RTS], &|_| vec![RTS], None);
        rt.memory_mut().write_u32(layout.tcb + TC_SPREG, 0);
        let mut out = Vec::new();
        let err = rt
            .run(&mut out, None)
            .expect_err("AddTask must refuse a TCB with no stack");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("AddTask") && msg.contains("no usable stack"),
            "{msg}"
        );
    }

    /// An odd `tc_SPReg`, within the stack's bounds, is refused at the call
    /// rather than becoming an address error at the task's first push.
    #[test]
    fn add_task_with_an_odd_stack_pointer_fails_loudly_461() {
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(0, &|_| vec![RTS], &|_| vec![RTS], None);
        let sp = rt.memory().read_u32(layout.tcb + TC_SPREG);
        rt.memory_mut().write_u32(layout.tcb + TC_SPREG, sp - 1);
        let mut out = Vec::new();
        let err = rt
            .run(&mut out, None)
            .expect_err("AddTask must refuse an odd stack pointer");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("AddTask") && msg.contains("no usable stack"),
            "{msg}"
        );
    }

    /// Gives `tcb` what amiga.lib's `CreateTask` gives it: one `MemList`
    /// on `tc_MemEntry` whose two entries are the TCB itself and the
    /// stack (both heap blocks here, as `AllocEntry` would make them).
    /// The test's TCB stays the static one `add_task_program` set up --
    /// the entry just names it -- except that a real `CreateTask` TCB
    /// lives in heap memory too, so the "TCB" entry is a separate heap
    /// block standing in for it (what matters is that `FreeEntry` gets
    /// every block back). Returns the heap's free bytes *before* the
    /// allocations.
    fn attach_create_task_mem_entry(rt: &mut Runtime<M68kCpu>, tcb: u32) -> u32 {
        let free_before = rt.heap_mut().free_bytes();
        let (mem_list, task_block, stack) = {
            let (heap, mem) = rt.heap_and_memory_mut();
            let mem_list = heap.alloc(mem, 32).unwrap(); // Node 14 + NumEntries 2 + 2 x MemEntry 8
            let task_block = heap.alloc(mem, 96).unwrap(); // sizeof(struct Task) 92, rounded
            let stack = heap.alloc(mem, 0x400).unwrap();
            (mem_list, task_block, stack)
        };
        let mem = rt.memory_mut();
        mem.write_u16(mem_list + 14, 2);
        mem.write_u32(mem_list + 16, task_block);
        mem.write_u32(mem_list + 20, 92);
        mem.write_u32(mem_list + 24, stack);
        mem.write_u32(mem_list + 28, 0x400);
        // The task runs on the heap stack, like a CreateTask task.
        mem.write_u32(tcb + TC_SPLOWER, stack);
        mem.write_u32(tcb + TC_SPUPPER, stack + 0x400);
        mem.write_u32(tcb + TC_SPREG, stack + 0x400);
        crate::execlist::init_list_header(mem, tcb + TC_MEMENTRY);
        crate::execlist::add_tail_impl(mem, tcb + TC_MEMENTRY, mem_list);
        free_before
    }

    #[test]
    fn rem_task_null_frees_the_tasks_tc_mementry_461() {
        // "RemTask will automagically free any memory lists attached to
        // the task's tc_MemEntry list": a CreateTask task's TCB and
        // stack come back to the heap when it RemTask(NULL)s itself --
        // measured as the free heap space being what it was before
        // CreateTask's AllocEntry.
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(
            0,
            &wait_then_report_marker,
            &|marker| {
                let mut w = write_marker_words(marker, 0x2D);
                w.extend_from_slice(&signal_parent_words());
                w.push(move_imm_to_a(1)); // A1 = NULL
                w.push(0);
                w.push(0);
                w.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask(NULL)
                w
            },
            None,
        );
        let free_before = attach_create_task_mem_entry(&mut rt, layout.tcb);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x2D, "the child ran on its heap stack");
        assert!(!rt.tasks().is_known(layout.tcb));
        assert_eq!(
            rt.heap_mut().free_bytes(),
            free_before,
            "the MemList and both of its blocks must be freed by RemTask(NULL)"
        );
    }

    #[test]
    fn rem_task_of_a_waiting_task_removes_it_and_frees_its_tc_mementry_461() {
        // RemTask(other): the child has signalled its parent and is
        // blocked in a Wait nothing will ever satisfy. The parent
        // removes it -- it must leave the scheduler (so the program's
        // exit is a clean one with nothing abandoned), and its
        // tc_MemEntry must be freed as for self-removal.
        let _guard = lock_host_break();
        let (mut rt, layout) = add_task_program(
            0,
            &|_| {
                let mut w = wait_words(JOIN_SIGNAL);
                w.push(move_imm_to_a(1)); // A1 = tcb
                w.push(((TRAP_TABLE_END + 0x800) >> 16) as u16);
                w.push((TRAP_TABLE_END + 0x800) as u16);
                w.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask(child)
                w.push(0x7000); // moveq #0,d0
                w.push(RTS);
                w
            },
            &|_| {
                let mut w = signal_parent_words();
                w.extend_from_slice(&wait_words([0x0002, 0x0000])); // never signalled
                w.push(RTS);
                w
            },
            None,
        );
        assert_eq!(
            layout.tcb,
            TRAP_TABLE_END + 0x800,
            "the tail hardcodes the TCB address"
        );
        let free_before = attach_create_task_mem_entry(&mut rt, layout.tcb);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
        assert!(
            !rt.tasks().is_known(layout.tcb),
            "RemTask(other) removed the waiting task"
        );
        assert_eq!(
            rt.heap_mut().free_bytes(),
            free_before,
            "its tc_MemEntry was freed"
        );
    }

    #[test]
    fn rem_task_of_an_unknown_task_fails_loudly_461() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = a pointer this runtime never saw
        words.push(0x0001);
        words.push(0x2340);
        words.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask
        words.push(RTS);
        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let err = rt
            .run(&mut out, None)
            .expect_err("a stale task pointer is a guest bug");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("RemTask") && msg.contains("unknown task"),
            "{msg}"
        );
    }

    #[test]
    fn rem_task_null_from_the_main_program_still_fails_loudly_461() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = NULL
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask(NULL)
        words.push(RTS);
        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let err = rt
            .run(&mut out, None)
            .expect_err("the CLI process removing itself");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("RemTask") && msg.contains("own process"),
            "{msg}"
        );
    }

    #[test]
    fn a_spinning_added_task_is_preempted_when_its_creators_delay_expires_461() {
        // Code-review finding, verified against real DiskSpeed 4.2: its
        // CPU-availability counter task never calls the system, so once
        // the main task's Delay handed it the CPU nothing ever took it
        // back and the run hung. The run loop now stops at the earliest
        // timer deadline, fires it, and lets a readied task of equal or
        // higher priority take over -- so this parent's Delay returns
        // and the program exits even though the child spins forever.
        let _guard = lock_host_break();
        let (mut rt, _) = add_task_program(
            0,
            &|_| {
                let mut w = movea_dos_base_to_a6().to_vec();
                w.push(0x7202); // moveq #2,d1 -- two ticks
                w.extend_from_slice(&jsr_disp16_a6(-198)); // Delay
                w.push(0x7009); // moveq #9,d0
                w.push(RTS);
                w
            },
            &|_| vec![0x60FE], // bra.s *
            None,
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 9,
            "the main task got the CPU back when its Delay expired"
        );
    }

    #[test]
    fn rem_task_of_a_task_blocked_in_obtain_semaphore_unlinks_its_request_461() {
        // Code-review finding: the removed task's SemaphoreRequest stayed
        // on ss_WaitQueue, so the next ReleaseSemaphore handed the
        // semaphore to a ghost and every later ObtainSemaphore deadlocked.
        // Parent holds the semaphore while the child blocks on it, then
        // removes the child, releases, and must be able to obtain again.
        let _guard = lock_host_break();
        let sem = TRAP_TABLE_END + 0x800 + 0x90; // 46 zeroed bytes below the stack
        let sem_to_a0 = |w: &mut Vec<u16>| {
            w.push(move_imm_to_a(0));
            w.push((sem >> 16) as u16);
            w.push(sem as u16);
        };
        let (mut rt, layout) = add_task_program(
            0,
            &|_| {
                let mut w = Vec::new();
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-558)); // InitSemaphore
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-564)); // ObtainSemaphore
                w.extend_from_slice(&wait_words(JOIN_SIGNAL)); // -> child runs, blocks
                w.push(move_imm_to_a(1)); // A1 = tcb
                w.push(((TRAP_TABLE_END + 0x800) >> 16) as u16);
                w.push((TRAP_TABLE_END + 0x800) as u16);
                w.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask(child)
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-570)); // ReleaseSemaphore
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-564)); // ObtainSemaphore: must not block
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-570)); // ReleaseSemaphore
                w.push(0x7000); // moveq #0,d0
                w.push(RTS);
                w
            },
            &|_| {
                let mut w = signal_parent_words();
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-564)); // ObtainSemaphore: blocks
                w.push(RTS);
                w
            },
            None,
        );
        assert_eq!(layout.tcb, TRAP_TABLE_END + 0x800);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("the semaphore must not be wedged");
        assert_eq!(code, 0);
        assert_eq!(
            rt.memory().read_u16(sem + 44) as i16,
            -1,
            "ss_QueueCount: free again, with the removed waiter uncounted"
        );
    }

    #[test]
    fn an_equal_priority_spinner_and_its_polling_creator_are_time_sliced_461() {
        // Code-review finding: a creator polling `while (!flag);` for an
        // equal-priority CreateTask child never yielded to it, and a
        // spinner handed the CPU on a tie never gave it back. Real exec
        // time-slices equal priorities (ExecBase.Quantum); so does the
        // run loop now. The child sets the marker and spins forever; the
        // parent polls the marker and exits with it -- both sides of
        // the slice have to work for this to finish at all.
        let _guard = lock_host_break();
        let (mut rt, _) = add_task_program(
            0,
            &|marker| {
                vec![
                    move_imm_to_a(0),
                    (marker >> 16) as u16,
                    marker as u16,
                    // poll: tst.l (a0); beq.s poll
                    0x4A90,
                    0x67FC,
                    move_a_indirect_to_d0(0),
                    RTS,
                ]
            },
            &|marker| {
                let mut w = write_marker_words(marker, 0x2E);
                w.push(0x60FE); // bra.s *
                w
            },
            None,
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x2E,
            "the parent saw the child's write within a quantum or two"
        );
    }

    #[test]
    fn rem_task_of_a_task_already_handed_a_semaphore_gives_it_back_461() {
        // Code-review finding: ReleaseSemaphore had handed the semaphore
        // to the blocked child (ss_Owner = child, Ready, not yet run)
        // when the parent RemTask'd it -- the grant was dropped and the
        // semaphore stayed owned by a ghost. The parent's own Obtain
        // afterwards must succeed.
        let _guard = lock_host_break();
        let sem = TRAP_TABLE_END + 0x800 + 0x90;
        let sem_to_a0 = |w: &mut Vec<u16>| {
            w.push(move_imm_to_a(0));
            w.push((sem >> 16) as u16);
            w.push(sem as u16);
        };
        let (mut rt, _) = add_task_program(
            0,
            &|_| {
                let mut w = Vec::new();
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-558)); // InitSemaphore
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-564)); // ObtainSemaphore
                w.extend_from_slice(&wait_words(JOIN_SIGNAL)); // -> child runs, blocks
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-570)); // ReleaseSemaphore: handed to the child
                w.push(move_imm_to_a(1)); // A1 = tcb
                w.push(((TRAP_TABLE_END + 0x800) >> 16) as u16);
                w.push((TRAP_TABLE_END + 0x800) as u16);
                w.extend_from_slice(&jsr_disp16_a6(-288)); // RemTask(child), before it ran
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-564)); // ObtainSemaphore: must not block
                w.push(0x7000); // moveq #0,d0
                w.push(RTS);
                w
            },
            &|_| {
                let mut w = signal_parent_words();
                sem_to_a0(&mut w);
                w.extend_from_slice(&jsr_disp16_a6(-564)); // ObtainSemaphore: blocks
                w.push(RTS);
                w
            },
            None,
        );
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("the semaphore must not stay with the ghost");
        assert_eq!(code, 0);
        assert_eq!(
            rt.memory().read_u32(sem + 40),
            rt.current_task(),
            "ss_Owner is the parent"
        );
    }

    // --- SetTaskPri scheduling (issue #254) ---

    /// Builds a program that spawns a `CreateNewProc` child at the
    /// parent's own priority (the real `NP_Priority` default), has the
    /// parent run `pri_program` (free to call `SetTaskPri` on itself
    /// however it likes -- returning its own words plus the relative
    /// index of each `move_imm_to_a(1)`'s immediate operand that needs
    /// the real parent task address patched in), then exits reporting
    /// whatever marker byte the child wrote (`0x2A` if the child got to
    /// run before the parent's own exit, `0` if it never did) -- shared
    /// by the two regression tests below, which differ only in
    /// `pri_program`.
    fn run_set_task_pri_scheduling_test(
        pri_program: impl FnOnce() -> (Vec<u16>, Vec<usize>),
    ) -> i32 {
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); pri_program; read marker ---
        words.extend_from_slice(&movea_dos_base_to_a6());
        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

        words.extend_from_slice(&movea_exec_base_to_a6());
        let pri_program_base = words.len();
        let (pri_words, parent_task_patch_offsets) = pri_program();
        words.extend_from_slice(&pri_words);

        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        // --- child: write the marker; fall off the end into the
        // task-exit stub ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;

        let marker_imm_idx_child = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x2A
        words.push(0);
        words.push(0x2A);
        words.push(move_d0_to_a_indirect(0)); // *marker_addr = D0
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR, pre-pushed by CreateNewProc

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        words[marker_imm_idx_child + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_child + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        // tags: [NP_ENTRY, child_entry], [TAG_DONE(0), 0] -- no
        // NP_Priority, so the child inherits the parent's own current
        // priority, per real CreateNewProc's documented default.
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        let parent_task = rt.current_task();
        for offset in parent_task_patch_offsets {
            let patch_addr = entry + ((pri_program_base + offset) as u32) * 2;
            rt.memory_mut().write_u32(patch_addr, parent_task);
        }

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed")
    }

    #[test]
    fn set_task_pri_to_the_same_priority_does_not_run_a_ready_task_of_that_priority() {
        // codewiz's issue #254 "yield-test.c", the "same" case: real
        // exec never reschedules on a tie, so the child (spawned at the
        // parent's own priority, CreateNewProc's default) must still
        // not have run by the time the parent reads the marker.
        let code = run_set_task_pri_scheduling_test(|| {
            let mut words = vec![
                move_imm_to_a(1), // A1 = parent task (patched below)
                0,
                0,
                move_imm_to_d(0), // D0 = 0 (same as the parent's own default priority)
                0,
                0,
            ];
            words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(self, same)
            (words, vec![1])
        });
        assert_eq!(
            code, 0,
            "same-priority SetTaskPri must not hand the CPU to an equal-priority ready task"
        );
    }

    #[test]
    fn set_task_pri_dip_then_restore_runs_a_ready_task_of_that_priority() {
        // codewiz's issue #254 "yield-test.c", the "dip and back" case
        // (`__gthread_yield()`'s real pattern): dropping below the
        // child's priority, even briefly, must hand it the CPU; the
        // child runs to completion (writing the marker) before the
        // parent's restoring second call ever gets to execute, let
        // alone its own exit.
        let code = run_set_task_pri_scheduling_test(|| {
            let mut words = vec![
                move_imm_to_a(1), // A1 = parent task (patched below)
                0,
                0,
                move_imm_to_d(0), // D0 = -1 (dip below the child's priority)
                0xFFFF,
                0xFFFF,
            ];
            words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(self, -1)
            let restore_patch_offset = words.len() + 1;
            words.push(move_imm_to_a(1)); // A1 = parent task again (patched below)
            words.push(0);
            words.push(0);
            words.push(move_imm_to_d(0)); // D0 = 0 (restore)
            words.push(0);
            words.push(0);
            words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(self, 0)
            (words, vec![1, restore_patch_offset])
        });
        assert_eq!(
            code, 0x2A,
            "dipping below a ready task's priority and restoring it must let that task run \
             during the dip"
        );
    }

    #[test]
    fn set_task_pri_dip_and_restore_inside_a_forbid_does_not_run_an_equal_priority_task() {
        // Issue #262: a reschedule that comes due inside `Forbid()` is
        // decided at the outermost `Permit()`, not at the
        // `SetTaskPri()`. Same dip-and-restore as above, but the whole
        // thing sits in a Forbid: by the Permit the parent is back at
        // the child's priority, and exec never preempts on a tie. (The
        // un-Forbidden version above hands the child the CPU during the
        // dip; deciding at the dip here would too.)
        let code = run_set_task_pri_scheduling_test(|| {
            let mut words = Vec::new();
            words.extend_from_slice(&jsr_disp16_a6(-132)); // Forbid
            let dip_patch_offset = words.len() + 1;
            words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
            words.push(0);
            words.push(0);
            words.push(move_imm_to_d(0)); // D0 = -1
            words.push(0xFFFF);
            words.push(0xFFFF);
            words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(self, -1)
            let restore_patch_offset = words.len() + 1;
            words.push(move_imm_to_a(1)); // A1 = parent task again (patched below)
            words.push(0);
            words.push(0);
            words.push(move_imm_to_d(0)); // D0 = 0
            words.push(0);
            words.push(0);
            words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(self, 0)
            words.extend_from_slice(&jsr_disp16_a6(-138)); // Permit
            (words, vec![dip_patch_offset, restore_patch_offset])
        });
        assert_eq!(
            code, 0,
            "the parent was back at the child's priority by the Permit, so the child must \
             not have run"
        );
    }

    #[test]
    fn a_priority_drop_inside_a_forbid_takes_effect_at_the_outermost_permit() {
        // The other half of issue #262: deferring must not mean
        // dropping. The parent lowers itself below the ready child
        // inside *nested* Forbids and stays lowered, so the child must
        // run by the outermost Permit. This pins down the dispatch
        // wiring -- the request survives `SetTaskPri`'s epilogue and is
        // acted on at `Permit`'s; that nothing runs *before* the
        // outermost Permit is pinned down by the scheduler-level tests
        // in `crate::taskswitch`.
        let code = run_set_task_pri_scheduling_test(|| {
            let mut words = Vec::new();
            words.extend_from_slice(&jsr_disp16_a6(-132)); // Forbid
            words.extend_from_slice(&jsr_disp16_a6(-132)); // Forbid (nested)
            let dip_patch_offset = words.len() + 1;
            words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
            words.push(0);
            words.push(0);
            words.push(move_imm_to_d(0)); // D0 = -1
            words.push(0xFFFF);
            words.push(0xFFFF);
            words.extend_from_slice(&jsr_disp16_a6(-300)); // SetTaskPri(self, -1)
            words.extend_from_slice(&jsr_disp16_a6(-138)); // Permit (inner: nothing yet)
            words.extend_from_slice(&jsr_disp16_a6(-138)); // Permit (outermost: child runs)
            (words, vec![dip_patch_offset])
        });
        assert_eq!(
            code, 0x2A,
            "the deferred reschedule must fire at the outermost Permit, with the parent still \
             below the child"
        );
    }

    // --- FindTask ---

    #[test]
    fn find_task_null_returns_current_task_with_readable_type_and_name() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = 0 (NULL)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // FindTask(NULL) -> D0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let task_addr = code as u32;
        assert_ne!(task_addr, 0, "FindTask(NULL) should return a real address");
        assert_eq!(task_addr, rt.current_task());

        assert_eq!(rt.memory().read_u8(task_addr + LN_TYPE), NT_PROCESS);
        let name_ptr = rt.memory().read_u32(task_addr + LN_NAME);
        assert_ne!(name_ptr, 0);
        assert_eq!(
            crate::guestmem::read_c_string(rt.memory(), name_ptr),
            PROCESS_NAME
        );
    }

    #[test]
    fn pr_return_addr_and_cli_default_stack_match_the_runcommand_convention() {
        // Issues #178 and #279: ixemul.library's startup code computes
        // its stack bounds from pr_ReturnAddr and decides whether to
        // extend from cli_DefaultStack; vbcc's minres.o startup reads
        // its own saved data block at pr_ReturnAddr - 8, i.e. relative
        // to an initial sp of pr_ReturnAddr - 4.
        // FlatMemory::new(0x2_0000) with the default 64 KiB stack
        // (DEFAULT_STACK_SIZE) gives top = 0x20000, stack_base =
        // 0x10000, pr_ReturnAddr = 0x1FFF8, sp = 0x1FFF4.
        let rt = runtime_with_program(&[RTS]);
        let mem = rt.memory();
        let task = rt.current_task();

        let pr_return_addr = mem.read_u32(task + PR_RETURNADDR_OFFSET);
        assert_eq!(
            pr_return_addr, 0x1FFF8,
            "pr_ReturnAddr should point 4 bytes *above* the initial sp (0x1FFF4)"
        );
        // [pr_ReturnAddr]: the reserved stack size, in bytes -- the
        // distance from this longword down to the stack's lower bound,
        // as on real AmigaOS, so `lower = pr_ReturnAddr - size` is
        // exact (libnix's __init_stk does precisely that).
        let size = mem.read_u32(pr_return_addr);
        assert_eq!(size, 0x1FFF8 - 0x10000);
        assert_eq!(pr_return_addr - size, 0x10000);
        // [pr_ReturnAddr - 4]: the return address the outermost rts
        // lands on, which is also the initial sp.
        assert_eq!(
            mem.read_u32(pr_return_addr - 4),
            crate::dispatch::EXIT_STUB_ADDR,
            "pr_ReturnAddr - 4 is the exit-stub return address at the initial sp"
        );
        // upper = pr_ReturnAddr + 8: the stack region's top, the other
        // derivation ixemul uses (lower from it is 8 bytes
        // conservative, exactly as on real AmigaOS).
        assert_eq!(pr_return_addr + 8, 0x20000);

        let cli_bptr = mem.read_u32(task + PR_CLI_OFFSET);
        let cli_addr = crate::guestmem::addr_from_bptr(cli_bptr);
        assert_eq!(
            mem.read_u32(cli_addr + CLI_DEFAULT_STACK_OFFSET),
            0x10000 / 4,
            "cli_DefaultStack is the reserved stack size in longwords"
        );
    }

    /// A child process's own port gets a signal bit a `PutMsg` can raise (the
    /// highest one the task has free): ARI's `ahi.device` puller waits on
    /// `1 << pr_MsgPort.mp_SigBit` and its opener `PutMsg`s to the port.
    #[test]
    fn a_new_process_port_gets_a_real_signal_bit() {
        let mut mem = FlatMemory::new(0x1000);
        let task = 0x100;
        mem.write_u32(task + TC_SIGALLOC, SIG_SYSTEM_RESERVED);
        init_msg_port_fields(&mut mem, task + PR_MSGPORT_OFFSET, task);
        give_process_port_a_signal(&mut mem, task);
        let port = task + PR_MSGPORT_OFFSET;
        assert_eq!(mem.read_u8(port + crate::execlist::MP_SIGBIT), 31);
        assert_eq!(
            mem.read_u32(task + TC_SIGALLOC),
            SIG_SYSTEM_RESERVED | (1 << 31)
        );
    }

    #[test]
    fn create_current_task_populates_pr_msgport_and_pr_cli() {
        let rt = runtime_with_program(&[RTS]);
        let task = rt.current_task();

        // pr_CLI is a real, non-NULL BPTR (see PR_CLI_OFFSET's doc).
        let cli_bptr = rt.memory().read_u32(task + PR_CLI_OFFSET);
        assert_ne!(cli_bptr, 0, "pr_CLI must be non-NULL for a CLI-style run");

        // pr_MsgPort is a real, valid, empty MsgPort owned by this task.
        let port = task + PR_MSGPORT_OFFSET;
        assert_eq!(
            rt.memory().read_u8(port + crate::execlist::LN_TYPE),
            crate::execlist::NT_MSGPORT
        );
        assert_eq!(
            rt.memory().read_u32(port + crate::execlist::MP_SIGTASK),
            task
        );
        let list_head = rt
            .memory()
            .read_u32(port + crate::execlist::MP_MSGLIST + crate::execlist::LH_HEAD);
        // An empty list's head node has a NULL ln_Succ (real AmigaOS
        // empty-list-header convention: head -> tail sentinel, whose own
        // ln_Succ is NULL).
        assert_eq!(
            rt.memory().read_u32(list_head + crate::execlist::LN_SUCC),
            0
        );
    }

    #[test]
    fn execbase_thistask_matches_current_task() {
        let rt = runtime_with_program(&[RTS]);
        let this_task = rt.memory().read_u32(
            crate::dispatch::EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_THISTASK_OFFSET,
        );
        assert_eq!(this_task, rt.current_task());
    }

    #[test]
    fn find_task_by_name_always_returns_null() {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"somename\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 placeholder, patched below
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // FindTask("somename")
        words.push(RTS);
        let str_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        words[1] = (str_addr >> 16) as u16;
        words[2] = str_addr as u16;

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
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
        assert_eq!(code, 0, "FindTask of a name should always return NULL");
    }

    // --- Alert ---

    #[test]
    fn alert_recoverable_returns_and_execution_continues() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(7)); // D7 = 0x01234567 (AT_DeadEnd clear)
        words.push(0x0123);
        words.push(0x4567);
        words.extend_from_slice(&jsr_disp16_a6(-108)); // Alert(a6)
        words.push(move_imm_to_d(0)); // D0 = 99, proving control returned here
        words.push(0);
        words.push(99);
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 99, "a recoverable alert should return to the caller");
    }

    #[test]
    fn alert_dead_end_fails_loudly_instead_of_pretending_to_continue() {
        let mut words = Vec::new();
        words.push(move_imm_to_d(7)); // D7 = 0x80000001 (AT_DeadEnd set)
        words.push(0x8000);
        words.push(0x0001);
        words.extend_from_slice(&jsr_disp16_a6(-108)); // Alert(a6)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let err = rt
            .run(&mut out, None)
            .expect_err("dead-end alert should fail");
        match err {
            crate::dispatch::RuntimeError::Dispatch(DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                ..
            }) => {
                assert_eq!(library, "exec.library");
                assert_eq!(lvo, -108);
                assert_eq!(handler_name, "Alert");
            }
            other => panic!("expected HandlerFailed, got {other:?}"),
        }
    }

    // --- SetSignal ---

    #[test]
    fn set_signal_sets_bits_returns_old_value() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 0x30 (new signals)
        words.push(0);
        words.push(0x30);
        words.push(move_imm_to_d(1)); // D1 = 0xF0 (mask)
        words.push(0);
        words.push(0xF0);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal -> D0 = old (0)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "first SetSignal call's old value should be 0");

        let task = rt.current_task();
        assert_eq!(
            rt.memory().read_u32(task + TC_SIGRECVD),
            0x30,
            "bits in the mask should now read the new value"
        );
    }

    #[test]
    fn set_signal_clears_bits_and_leaves_unmasked_bits_untouched() {
        let _guard = lock_host_break();
        // First call: set 0xFF under mask 0xFF (recvd = 0xFF).
        // Second call: set 0x00 under mask 0x0F (clears low nibble only).
        let mut words = Vec::new();
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(0xFF);
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0xFF);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // recvd = 0xFF

        words.push(move_imm_to_d(0)); // D0 = 0 (new)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1)); // D1 = 0x0F (mask)
        words.push(0);
        words.push(0x0F);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // recvd should become 0xF0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let task = rt.current_task();
        assert_eq!(rt.memory().read_u32(task + TC_SIGRECVD), 0xF0);
    }

    // --- AllocSignal / FreeSignal ---

    #[test]
    fn alloc_signal_specific_bit_then_double_alloc_fails() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 20
        words.push(0);
        words.push(20);
        words.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(20) -> D0 = 20
        words.push(move_d0_to_d(2)); // D2 = 20 (kept)

        words.push(move_imm_to_d(0)); // D0 = 20 again
        words.push(0);
        words.push(20);
        words.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(20) again -> D0 = -1
        // exit code = D0 (should be -1, i.e. 0xFFFFFFFF)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, -1,
            "re-allocating an already-allocated bit should fail"
        );
    }

    #[test]
    fn alloc_signal_any_prefers_high_bits() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = -1 (any)
        words.push(0xFFFF);
        words.push(0xFFFF);
        words.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(-1)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 31,
            "AllocSignal(-1) should hand out the highest free bit first"
        );
    }

    #[test]
    fn alloc_trap_any_hands_out_the_highest_free_trap() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        for _ in 0..2 {
            words.push(move_imm_to_d(0)); // D0 = -1 (any)
            words.push(0xFFFF);
            words.push(0xFFFF);
            words.extend_from_slice(&jsr_disp16_a6(-342)); // AllocTrap(-1)
        }
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        // TRAP #15 is reserved, so 14 and then 13, as on AmigaOS.
        assert_eq!(code, 13, "the second AllocTrap(-1) should get TRAP #13");
    }

    #[test]
    fn alloc_trap_of_a_taken_trap_fails() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        for _ in 0..2 {
            words.push(move_imm_to_d(0)); // D0 = 3
            words.push(0);
            words.push(3);
            words.extend_from_slice(&jsr_disp16_a6(-342)); // AllocTrap(3)
        }
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "TRAP #3 is taken by the first AllocTrap(3)");
    }

    #[test]
    fn free_trap_makes_the_trap_available_again() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        for lvo in [-342, -348, -342] {
            words.push(move_imm_to_d(0)); // D0 = 5
            words.push(0);
            words.push(5);
            words.extend_from_slice(&jsr_disp16_a6(lvo)); // AllocTrap/FreeTrap(5)
        }
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 5, "AllocTrap(5) after FreeTrap(5) should succeed");
    }

    #[test]
    fn alloc_trap_and_free_trap_keep_tc_trap_alloc() {
        // AllocTrap(2) and AllocTrap(16), then FreeTrap of a trap never
        // allocated (5), of 16 and of -1: only TRAP #2 stays allocated.
        let _guard = lock_host_break();
        let mut words = Vec::new();
        let calls = [
            (-342, 2u32),
            (-342, 16),
            (-348, 5),
            (-348, 16),
            (-348, 0xFFFF_FFFF),
        ];
        for (lvo, n) in calls {
            words.push(move_imm_to_d(0));
            words.push((n >> 16) as u16);
            words.push(n as u16);
            words.extend_from_slice(&jsr_disp16_a6(lvo));
            if (lvo, n) == (-342, 16) {
                words.push(move_d0_to_d(2)); // D2 = AllocTrap(16)
            }
        }
        words.push(0x2002); // move.l d2,d0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "there is no TRAP #16");
        let mem = rt.memory();
        let task = mem.read_u32(EXEC_LIBRARY_BASE + 276); // ThisTask
        assert_eq!(
            mem.read_u16(task + TC_TRAPALLOC),
            TRAP_SYSTEM_RESERVED | 1 << 2
        );
    }

    #[test]
    fn alloc_trap_reads_only_the_low_word_of_d0() {
        // As on AmigaOS: 0x8000000F asks for the reserved TRAP #15 and
        // fails, 0x0000FFFF means any (14), and 0x00010003 takes TRAP #3
        // and comes back unchanged.
        let _guard = lock_host_break();
        let mut words = Vec::new();
        for (n, keep) in [(0x8000_000Fu32, 1), (0x0000_FFFF, 2), (0x0001_0003, 3)] {
            words.push(move_imm_to_d(0));
            words.push((n >> 16) as u16);
            words.push(n as u16);
            words.extend_from_slice(&jsr_disp16_a6(-342)); // AllocTrap
            words.push(move_d0_to_d(keep));
        }
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let regs = [1, 2, 3].map(|n| rt.cpu().data_register(DataRegister(n)));
        assert_eq!(regs, [u32::MAX, 14, 0x0001_0003]);
        let mem = rt.memory();
        let task = mem.read_u32(EXEC_LIBRARY_BASE + 276); // ThisTask
        assert_eq!(
            mem.read_u16(task + TC_TRAPALLOC),
            TRAP_SYSTEM_RESERVED | 1 << 14 | 1 << 3
        );
    }

    #[test]
    fn host_break_goes_to_the_main_task_not_the_running_one_359() {
        let _guard = lock_host_break();
        let main = 0x1000;
        let worker = 0x2000;
        let mut mem = FlatMemory::new(0x8000);
        let mut tasks = TaskScheduler::new(main);
        tasks.spawn_ready(
            worker,
            crate::cpu::RegisterSnapshot {
                d: [0; 8],
                a: [0; 8],
                pc: 0,
                sr: 0,
                fpu: None,
            },
            0,
            0x1000,
        );
        tasks.commit(worker); // the worker is running when the break is noticed

        PENDING_HOST_BREAK.store(true, Ordering::SeqCst);
        fold_pending_host_break(&mut mem, &mut tasks);

        assert_eq!(mem.read_u32(main + TC_SIGRECVD), SIGBREAKF_CTRL_C);
        assert_eq!(
            mem.read_u32(worker + TC_SIGRECVD),
            0,
            "the worker must not absorb the CLI's Ctrl-C"
        );
        assert!(!PENDING_HOST_BREAK.load(Ordering::SeqCst), "taken");
    }

    #[test]
    fn alloc_signal_clears_a_stale_received_bit_359() {
        // The autodoc: "The signal associated with the bit will be
        // properly initialized (cleared)". A bit received after a
        // FreeSignal must not satisfy the new owner's first Wait.
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 1<<31 ...
        words.push(0x8000);
        words.push(0x0000);
        words.push(move_imm_to_d(1)); // ... D1 = 1<<31
        words.push(0x8000);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal(1<<31, 1<<31)
        words.push(move_imm_to_d(0)); // D0 = -1 (any bit: the highest, 31)
        words.push(0xFFFF);
        words.push(0xFFFF);
        words.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(-1)
        words.push(move_imm_to_d(0));
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal(0, 0) -> current set
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "the stale bit 31 must be gone after AllocSignal");
    }

    /// Regression test for a real bug: a `BYTE` parameter like
    /// `AllocSignal`'s `signalNum` only guarantees `D0`'s low byte is
    /// meaningful -- a real compiler is not obligated to sign-extend the
    /// upper three bytes when passing `-1`. This reproduces exactly that
    /// real-world shape (`D0 = 0x000000FF`, not `0xFFFFFFFF`) -- what a
    /// real SAS/C-compiled `AllocSignal(-1)` call left in `D0`, caught
    /// via `bsdsocktest`'s own `alloc_signal()` wrapper failing every
    /// single allocation, even the very first one on a freshly booted
    /// task.
    #[test]
    fn alloc_signal_minus_one_as_a_plain_byte_still_means_any() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 0x000000FF -- byte -1, NOT sign-extended
        words.push(0x0000);
        words.push(0x00FF);
        words.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(-1)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 31,
            "a byte-only -1 (0x000000FF) must still mean \"any free bit\", not \"bit 255\""
        );
    }

    #[test]
    fn alloc_signal_exhaustion_returns_minus_one() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        // Allocate every one of the 16 application-range bits (16..32)
        // one at a time via AllocSignal(-1), then try one more.
        for _ in 0..16 {
            words.push(move_imm_to_d(0));
            words.push(0xFFFF);
            words.push(0xFFFF);
            words.extend_from_slice(&jsr_disp16_a6(-330));
        }
        // 16 more, exhausting the low (system) range too.
        for _ in 0..16 {
            words.push(move_imm_to_d(0));
            words.push(0xFFFF);
            words.push(0xFFFF);
            words.extend_from_slice(&jsr_disp16_a6(-330));
        }
        // One more: every bit is now allocated -- should fail.
        words.push(move_imm_to_d(0));
        words.push(0xFFFF);
        words.push(0xFFFF);
        words.extend_from_slice(&jsr_disp16_a6(-330));
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "AllocSignal(-1) with every bit taken should fail");
    }

    #[test]
    fn free_signal_clears_bit_allowing_realloc() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // AllocSignal(20)
        words.push(0);
        words.push(20);
        words.extend_from_slice(&jsr_disp16_a6(-330));

        words.push(move_imm_to_d(0)); // FreeSignal(20)
        words.push(0);
        words.push(20);
        words.extend_from_slice(&jsr_disp16_a6(-336));

        words.push(move_imm_to_d(0)); // AllocSignal(20) again -- should succeed now
        words.push(0);
        words.push(20);
        words.extend_from_slice(&jsr_disp16_a6(-330));
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 20,
            "AllocSignal(20) should succeed again after FreeSignal(20)"
        );
    }

    #[test]
    fn free_signal_minus_one_is_a_no_op() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = -1
        words.push(0xFFFF);
        words.push(0xFFFF);
        words.extend_from_slice(&jsr_disp16_a6(-336)); // FreeSignal(-1)
        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("FreeSignal(-1) should be a no-op, not an error");
        assert_eq!(code, 0);
    }

    // --- Signal + Wait ---

    #[test]
    fn signal_current_task_then_wait_returns_satisfied_subset() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        // Signal(current_task, 0x30): A1 = current task addr, D0 = 0x30.
        // FindTask(NULL) first, to get the address into A1.
        words.push(move_imm_to_a(1)); // A1 = 0 (NULL) for FindTask
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // FindTask(NULL) -> D0
        words.push(0x2240); // movea.l d0,a1 (A1 = task addr)

        words.push(move_imm_to_d(0)); // D0 = 0x30 (signals)
        words.push(0);
        words.push(0x30);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal(task, 0x30)

        words.push(move_imm_to_d(0)); // D0 = 0xF0 (wait for a superset)
        words.push(0);
        words.push(0xF0);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait(0xF0) -> D0 = 0x30 (satisfied subset)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x30,
            "Wait should return exactly the satisfied subset of the requested signals"
        );

        // The satisfied bits should have been cleared from tc_SigRecvd.
        let task = rt.current_task();
        assert_eq!(rt.memory().read_u32(task + TC_SIGRECVD), 0);
    }

    #[test]
    fn signal_to_unknown_task_fails_loudly() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = some bogus address
        words.push((TRAP_TABLE_END >> 16) as u16);
        words.push((TRAP_TABLE_END + 0x500) as u16);
        words.push(move_imm_to_d(0)); // D0 = 1
        words.push(0);
        words.push(1);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal(bogus, 1)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unknown task"),
            "expected an unknown-task diagnostic, got: {msg}"
        );
    }

    /// `MOVE.L D0,(A0)` (destination `(An)` indirect, source `Dn`
    /// direct). Generalizes `move_d0_to_d`'s base opcode the same way
    /// `movea_dn`-style helpers elsewhere in this crate generalize
    /// `movea_imm`'s: `0x2000` (size long, dest reg 0, dest mode `000`
    /// Dn, src mode `000` src reg `000`=D0) with the destination
    /// register substituted in at bits 11-9 and its mode changed to
    /// `010` ((An) indirect, bits 8-6).
    fn move_d0_to_a_indirect(an: u16) -> u16 {
        0x2080 | (an << 9)
    }

    /// `MOVE.L (A0),D0` (destination `Dn` direct, source `(An)`
    /// indirect) -- the load counterpart of
    /// [`move_d0_to_a_indirect`].
    fn move_a_indirect_to_d0(an: u16) -> u16 {
        0x2010 | an
    }

    /// The vbcc `minres.o` idiom, as a word sequence: stash `marker`
    /// at entry `sp - 4` (the startup's own data block), then recover
    /// it the way `_exit`/`_geta4` do -- through
    /// `ExecBase->ThisTask->pr_ReturnAddr - 8` -- leaving it in `D0`
    /// and the stack pointer where it started. See
    /// [`PR_RETURNADDR_OFFSET`]'s doc (issue #279).
    fn minres_stash_and_recover(marker: u16) -> Vec<u16> {
        vec![
            0x2F3C, 0, marker, // move.l #marker,-(sp)
            0x2C78, 0x0004, // movea.l (4).w,a6         ; ExecBase
            0x206E, 0x0114, // movea.l 276(a6),a0       ; ThisTask
            0x2068, 0x00B0, // movea.l 176(a0),a0       ; pr_ReturnAddr
            0x2028, 0xFFF8, // move.l -8(a0),d0         ; the stashed block
            0x588F, // addq.l #4,sp             ; drop the stash
        ]
    }

    #[test]
    fn minres_style_startup_recovers_its_block_through_pr_return_addr() {
        // Issue #279: vbcc's resident startup (`minres.o`) saves the
        // block it AllocMem'd at entry `sp - 4` and reads it back at
        // `pr_ReturnAddr - 8` to FreeMem it, which only works when the
        // entry frame has the stack size *above* the return address
        // (`sp == pr_ReturnAddr - 4`). volamos built that frame the
        // other way round, so an empty `vc +aos68kr` program died at
        // exit with a bogus FreeMem. The exit code here is the
        // recovered marker: a frame off by so much as a longword
        // reports something else.
        let _guard = lock_host_break();
        let mut words = minres_stash_and_recover(0x2A2A);
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        let entry = TRAP_TABLE_END;
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + (words.len() as u32) * 2 + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x2A2A,
            "a minres.o-style startup must read back its own block at \
             pr_ReturnAddr - 8"
        );
    }

    #[test]
    fn create_new_proc_child_gets_its_own_pr_return_addr_frame() {
        // Issue #279, the CreateNewProc side: a child's stack gets the
        // same entry frame as the main task's, with pr_ReturnAddr
        // pointing into the child's own stack -- before this it was
        // left at 0 (and the child would have read the *parent's*
        // frame had it inherited one). The child runs the minres.o
        // idiom and leaves what it recovered in the marker the parent
        // reports, so a missing or misplaced frame reports something
        // other than the marker it stashed.
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); Wait(join signal); read marker ---
        words.extend_from_slice(&movea_dos_base_to_a6());
        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait

        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        // --- child: the minres.o idiom on its own stack; store what it
        // recovered in the marker; Signal(parent); exit ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.extend_from_slice(&minres_stash_and_recover(0x3B3B));
        let marker_imm_idx_child = words.len();
        words.push(move_imm_to_a(1)); // A1 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_d0_to_a_indirect(1)); // *marker_addr = D0

        words.extend_from_slice(&movea_exec_base_to_a6());
        let parent_task_imm_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        words[marker_imm_idx_child + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_child + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        let parent_task = rt.current_task();
        let parent_task_patch_addr = entry + (parent_task_imm_idx as u32) * 2 + 2;
        rt.memory_mut()
            .write_u32(parent_task_patch_addr, parent_task);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x3B3B,
            "the child should recover its own stashed block through its \
             own pr_ReturnAddr frame"
        );
    }

    #[test]
    fn create_new_proc_runs_a_second_task_that_signals_the_parent() {
        // End-to-end exercise of issue #121's whole mechanism: CreateNewProc
        // spawns a real second task; the parent blocks in Wait (switching to
        // the child, the only Ready task); the child runs its own code (on
        // its own stack, with its own registers -- proven by having it
        // write a marker byte only it knows), Signals the parent (marking
        // it Ready, without switching itself), then falls off the end into
        // the task-exit stub (switching back to the parent); the parent's
        // Wait call re-traps, now finds the signal satisfied, and resumes
        // for real. The marker the child wrote is what the parent's exit
        // code reports, so a wrong value anywhere in this chain -- the
        // child never running, running on the wrong stack, or the parent
        // resuming before the child actually ran -- fails the assertion.
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); Wait(SIGNAL); read marker ---
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);

        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait

        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        // --- child: write the marker; Signal(parent, join signal); fall
        // off the end into the task-exit stub ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;

        let marker_imm_idx_child = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x2A
        words.push(0);
        words.push(0x2A);
        words.push(move_d0_to_a_indirect(0)); // *marker_addr = D0

        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);

        let parent_task_imm_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = parent task (patched below,
        words.push(0); // once the parent's task address is known --
        words.push(0); // see this test's note on why it's patched
        // post-construction rather than predicted here.
        words.push(move_imm_to_d(0)); // D0 = 0x00010000
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR, pre-pushed on the
        // child's own stack by CreateNewProc.

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        words[marker_imm_idx_child + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_child + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        // tags: [NP_ENTRY, child_entry], [TAG_DONE(0), 0]
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        // The parent's task address depends on exactly how many heap
        // allocations Runtime::new made before create_current_task
        // (currently none, but that's an implementation detail this test
        // shouldn't have to predict) -- read it back from the real
        // Runtime instead of hardcoding it, and patch the child's
        // immediate operand with the real value.
        let parent_task = rt.current_task();
        let parent_task_patch_addr = entry + (parent_task_imm_idx as u32) * 2 + 2;
        rt.memory_mut()
            .write_u32(parent_task_patch_addr, parent_task);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x2A,
            "the parent should read the marker only the child task's own \
             code could have written, proving the child actually ran"
        );
    }

    /// Runs the "child writes a marker, signals the parent" program of
    /// `create_new_proc_runs_a_second_task_that_signals_the_parent`, but
    /// with the child's code in a one-segment seglist registered the way
    /// `LoadSeg` does, started by `NP_Seglist` (issue #346). `free` is
    /// `NP_FreeSeglist`'s value, or `None` to omit the tag; `bogus_seglist`
    /// passes a `BPTR` no `LoadSeg` returned; `also_entry` adds an
    /// `NP_Entry` that would crash if it were chosen; `child_unloads_seglist`
    /// has the child `UnLoadSeg` its own seglist as its last act (the bytes
    /// are still there for its final `rts`, as nothing poisons freed
    /// memory without `--sanitize`). Returns the run's result, the
    /// runtime afterwards, and the seglist's `BPTR`.
    fn run_np_seglist_program(
        free: Option<u32>,
        bogus_seglist: bool,
        also_entry: bool,
        child_unloads_seglist: bool,
    ) -> (
        Result<i32, crate::dispatch::RuntimeError>,
        Runtime<M68kCpu>,
        u32,
    ) {
        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);
        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc
        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        // The child: *marker_addr = 0x2A; Signal(parent, join signal).
        let mut child = Vec::new();
        child.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        child.push(0);
        child.push(0);
        child.push(move_imm_to_d(0)); // D0 = 0x2A
        child.push(0);
        child.push(0x2A);
        child.push(move_d0_to_a_indirect(0)); // *marker_addr = D0
        child.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        child.push((EXEC_LIBRARY_BASE >> 16) as u16);
        child.push(EXEC_LIBRARY_BASE as u16);
        child.push(move_imm_to_a(1)); // A1 = parent task (patched below)
        child.push(0);
        child.push(0);
        child.push(move_imm_to_d(0)); // D0 = 0x00010000
        child.push(0x0001);
        child.push(0x0000);
        child.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        let unload_idx = child.len();
        if child_unloads_seglist {
            child.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
            child.push((DOS_LIBRARY_BASE >> 16) as u16);
            child.push(DOS_LIBRARY_BASE as u16);
            child.push(move_imm_to_d(1)); // D1 = the seglist (patched below)
            child.push(0);
            child.push(0);
            child.extend_from_slice(&jsr_disp16_a6(-156)); // UnLoadSeg
        }
        child.push(RTS); // -> TASK_EXIT_STUB_ADDR

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 64;
        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        child[1] = (marker_addr >> 16) as u16;
        child[2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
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
        let parent_task = rt.current_task();
        child[11] = (parent_task >> 16) as u16;
        child[12] = parent_task as u16;

        // One segment in the guest heap, laid out as `LoadSeg` does:
        // `seg_length`, `next_seg` (0), then the code. The `BPTR` points
        // at `next_seg`.
        let size = 8 + (child.len() as u32) * 2;
        let (heap, mem) = rt.heap_and_memory_mut();
        let seg = heap.alloc(mem, size).expect("heap has room");
        mem.write_u32(seg, size);
        mem.write_u32(seg + 4, 0);
        load_words(mem, seg + 8, &child);
        let bptr = seg_bptr(seg);
        if child_unloads_seglist {
            let at = seg + 8 + ((unload_idx + 4) as u32) * 2;
            mem.write_u32(at, bptr);
        }
        rt.dos.seglists.insert(bptr, vec![seg]);

        let named = if bogus_seglist { 0x1234 } else { bptr };
        rt.memory_mut().write_u32(tags_addr, NP_SEGLIST);
        rt.memory_mut().write_u32(tags_addr + 4, named);
        let mut next = tags_addr + 8;
        if also_entry {
            rt.memory_mut().write_u32(next, NP_ENTRY);
            rt.memory_mut().write_u32(next + 4, 0x1234);
            next += 8;
        }
        if let Some(value) = free {
            rt.memory_mut().write_u32(next, NP_FREESEGLIST);
            rt.memory_mut().write_u32(next + 4, value);
            next += 8;
        }
        rt.memory_mut().write_u32(next, 0);
        rt.memory_mut().write_u32(next + 4, 0);

        let mut out = Vec::new();
        let result = rt.run(&mut out, None);
        (result, rt, bptr)
    }

    fn seg_bptr(seg: u32) -> u32 {
        crate::guestmem::bptr_from_addr(seg + 4)
    }

    #[test]
    fn create_new_proc_np_seglist_runs_the_seglists_first_segment() {
        let _guard = lock_host_break();
        let (result, _rt, _bptr) = run_np_seglist_program(None, false, false, false);
        assert_eq!(
            result.expect("run should succeed"),
            0x2A,
            "the child must start at the first segment's code (BPTR address + 4); \
             the marker only that code writes is the parent's exit code"
        );
    }

    #[test]
    fn create_new_proc_np_seglist_is_kept_unless_np_freeseglist_is_true() {
        // The NDK 3.2 autodoc's BUGS: the default was always FALSE.
        let _guard = lock_host_break();
        for free in [None, Some(0)] {
            let (result, rt, bptr) = run_np_seglist_program(free, false, false, false);
            result.expect("run should succeed");
            assert!(
                rt.dos.seglists.contains_key(&bptr),
                "NP_FreeSeglist {free:?}: the caller still owns the seglist after the \
                 child exits"
            );
        }
    }

    #[test]
    fn create_new_proc_np_freeseglist_unloads_the_seglist_when_the_child_exits() {
        let _guard = lock_host_break();
        let (result, mut rt, bptr) = run_np_seglist_program(Some(1), false, false, false);
        result.expect("run should succeed");
        assert!(
            !rt.dos.seglists.contains_key(&bptr),
            "NP_FreeSeglist TRUE: the process UnLoadSegs its seglist as it ends"
        );
        let seg = crate::guestmem::addr_from_bptr(bptr) - 4;
        assert!(
            rt.heap_mut().size_of_live_alloc(seg).is_none(),
            "the segment's heap block is released with it"
        );
    }

    #[test]
    fn create_new_proc_np_seglist_wins_over_np_entry() {
        // Both tags is documented as invalid; which one real DOS prefers
        // is unchecked, so this only pins the choice made here. The bogus
        // `NP_Entry` would crash the child if it were used.
        let _guard = lock_host_break();
        let (result, _rt, _bptr) = run_np_seglist_program(None, false, true, false);
        assert_eq!(result.expect("run should succeed"), 0x2A);
    }

    #[test]
    fn create_new_proc_np_freeseglist_of_an_already_unloaded_seglist_is_an_error_not_a_panic() {
        // The seglist is the guest's: it may UnLoadSeg it itself while the
        // process still owns it for NP_FreeSeglist. The exit must report
        // that, not take the host down.
        let _guard = lock_host_break();
        let (result, _rt, _bptr) = run_np_seglist_program(Some(1), false, false, true);
        let err = result.expect_err("the exit has nothing left to unload");
        assert!(
            err.to_string().contains("NP_FreeSeglist"),
            "the error should name the tag: {err}"
        );
    }

    #[test]
    fn create_new_proc_np_seglist_that_was_never_loaded_fails_loudly() {
        let _guard = lock_host_break();
        let (result, _rt, _bptr) = run_np_seglist_program(None, true, false, false);
        let err = result.expect_err("a bogus seglist would jump into garbage");
        assert!(
            err.to_string().contains("NP_Seglist"),
            "the error should name the tag: {err}"
        );
    }

    #[test]
    fn create_new_proc_frees_the_childs_stack_and_process_struct_on_exit() {
        // codewiz's issue #254 "proc-mem.c" repro, scaled down from 50
        // processes to 3 (the mechanism is the same regardless of
        // count -- this just needs to prove a child's heap allocations
        // come back, not survive a long-running fuzz test): three
        // CreateNewProc children, one after another, each immediately
        // Signal-ing the parent and exiting. If their stack/`struct
        // Process`/name string are freed on exit (this fix), the
        // host-measured free heap space is identical before the first
        // spawn and after the last child's exit; before this fix, each
        // iteration leaked a stack's worth permanently.
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: [CreateNewProc(tags); Wait(SIGNAL)] x3; exit ---
        let mut tags_imm_idxs = Vec::new();
        for _ in 0..3 {
            words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
            words.push((DOS_LIBRARY_BASE >> 16) as u16);
            words.push(DOS_LIBRARY_BASE as u16);
            tags_imm_idxs.push(words.len());
            words.push(move_imm_to_d(1)); // D1 = tags (patched below, same
            words.push(0); // tags block reused for every iteration --
            words.push(0); // nothing here mutates it)
            words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

            words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
            words.push((EXEC_LIBRARY_BASE >> 16) as u16);
            words.push(EXEC_LIBRARY_BASE as u16);
            words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
            words.push(0x0001);
            words.push(0x0000);
            words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
        }
        words.push(RTS); // -> EXIT_STUB_ADDR

        // --- child (one shared entry point, reused by all three spawns):
        // Signal(parent, join signal); fall off the end into the
        // task-exit stub ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;

        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        let parent_task_imm_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR, pre-pushed on each
        // child's own stack by CreateNewProc.

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let tags_addr = code_end + 16;
        let load_end = tags_addr + 32;

        // One tags block, reused by all three (structurally identical)
        // CreateNewProc call sites.
        for idx in tags_imm_idxs {
            words[idx + 1] = (tags_addr >> 16) as u16;
            words[idx + 2] = tags_addr as u16;
        }

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        // tags: [NP_ENTRY, child_entry], [TAG_DONE(0), 0]
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        let parent_task = rt.current_task();
        let parent_task_patch_addr = entry + (parent_task_imm_idx as u32) * 2 + 2;
        rt.memory_mut()
            .write_u32(parent_task_patch_addr, parent_task);

        let free_before = rt.heap_mut().free_bytes();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let free_after = rt.heap_mut().free_bytes();
        assert_eq!(
            free_before, free_after,
            "each CreateNewProc child's stack, struct Process, and name string must be \
             fully freed by the time it exits -- any difference here is exactly the leak \
             issue #254 reported (64 KB per process, in the real repro)"
        );
    }

    #[test]
    fn create_new_proc_child_input_is_np_input_as_given() {
        // As the test above, but the child stores what Input() returns:
        // NP_Input's value, unchecked, as real DOS stores it in pr_CIS
        // (libpthread passes a thread's slot number there). The child
        // exits with the default NP_CloseInput, so the exit path also
        // closes that non-handle, harmlessly.
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); Wait(SIGNAL); read marker ---
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);
        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc
        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS);

        // --- child: *marker = Input(); Signal(parent, join signal) ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // Input
        let marker_imm_idx_child = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_d0_to_a_indirect(0)); // *marker_addr = D0
        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        let parent_task_imm_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        words[marker_imm_idx_child + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_child + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        // tags: [NP_ENTRY, child_entry], [NP_INPUT, 0x1234], [TAG_DONE, 0]
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, NP_INPUT);
        mem.write_u32(tags_addr + 12, 0x1234);
        mem.write_u32(tags_addr + 16, 0);
        mem.write_u32(tags_addr + 20, 0);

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
        let parent_task = rt.current_task();
        let parent_task_patch_addr = entry + (parent_task_imm_idx as u32) * 2 + 2;
        rt.memory_mut()
            .write_u32(parent_task_patch_addr, parent_task);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x1234, "the child's Input() should be NP_Input");
    }

    #[test]
    fn create_new_proc_child_starts_in_user_mode() {
        // A new process starts in user mode with a clear status register, as
        // exec's `AddTask` and DOS's `CreateNewProc` make it (issue #422), not
        // in the supervisor state of its parent's (here, every volamos task
        // used to be): the child stores the S bit of its SR (`MOVE from SR` is
        // allowed in user mode on the 68000 this runs on), and the parent
        // exits with it.
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); Wait(SIGNAL); read marker ---
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);
        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc
        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS);

        // --- child: *marker = Input(); Signal(parent, join signal) ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);
        words.push(0x40C0); // move.w sr,d0
        words.extend_from_slice(&[0x0280, 0x0000, 0x2000]); // andi.l #$2000,d0
        let marker_imm_idx_child = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_d0_to_a_indirect(0)); // *marker_addr = D0
        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        let parent_task_imm_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        words[marker_imm_idx_child + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_child + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        mem.write_u32(marker_addr, 0xFFFF);
        // tags: [NP_ENTRY, child_entry], [TAG_DONE, 0]
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        let parent_task = rt.current_task();
        let parent_task_patch_addr = entry + (parent_task_imm_idx as u32) * 2 + 2;
        rt.memory_mut()
            .write_u32(parent_task_patch_addr, parent_task);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "the child ran in user mode");
    }

    #[test]
    fn task_switch_runs_tc_switch_and_tc_launch_on_the_outgoing_and_incoming_task() {
        // Issue #237: when the parent loses the CPU (blocking in Wait,
        // switching to the child) its tc_Switch must run, and when it
        // gets the CPU back (the child Signals it and exits) its
        // tc_Launch must run -- both real guest subroutines, not just
        // flags this runtime ignores. Exercised on the parent for both
        // halves (rather than needing the child's own, dynamically
        // allocated struct patched from guest code): the parent's own
        // task address is known before `rt.run()`, so TF_SWITCH/
        // TF_LAUNCH and tc_Switch/tc_Launch can be poked in directly,
        // same as the existing test patches the parent's task address
        // into the child's Signal call.
        let _guard = lock_host_break();
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); Wait(SIGNAL); read marker ---
        words.push(move_imm_to_a(6)); // A6 = DOS_LIBRARY_BASE
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);

        let tags_imm_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000 (the join signal)
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait

        let marker_imm_idx_parent = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker_addr
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        // --- child: write the marker; Signal(parent, join signal); fall
        // off the end into the task-exit stub ---
        let child_entry = TRAP_TABLE_END + (words.len() as u32) * 2;

        let marker_imm_idx_child = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x2A
        words.push(0);
        words.push(0x2A);
        words.push(move_d0_to_a_indirect(0)); // *marker_addr = D0

        words.push(move_imm_to_a(6)); // A6 = EXEC_LIBRARY_BASE
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);

        let parent_task_imm_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x00010000
        words.push(0x0001);
        words.push(0x0000);
        words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR

        // --- tc_Switch: *switch_marker_addr = 0x53 ('S'); rts (into
        // the trampoline's continuation stub, not a real caller) ---
        let switch_entry = TRAP_TABLE_END + (words.len() as u32) * 2;
        let switch_marker_imm_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = switch_marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x53
        words.push(0);
        words.push(0x53);
        words.push(move_d0_to_a_indirect(0));
        words.push(RTS);

        // --- tc_Launch: *launch_marker_addr = 0x4C ('L'); rts ---
        let launch_entry = TRAP_TABLE_END + (words.len() as u32) * 2;
        let launch_marker_imm_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = launch_marker_addr (patched below)
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(0)); // D0 = 0x4C
        words.push(0);
        words.push(0x4C);
        words.push(move_d0_to_a_indirect(0));
        words.push(RTS);

        let entry = TRAP_TABLE_END;
        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let switch_marker_addr = marker_addr + 16;
        let launch_marker_addr = switch_marker_addr + 16;
        let tags_addr = launch_marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_imm_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_imm_idx + 2] = tags_addr as u16;
        words[marker_imm_idx_parent + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_parent + 2] = marker_addr as u16;
        words[marker_imm_idx_child + 1] = (marker_addr >> 16) as u16;
        words[marker_imm_idx_child + 2] = marker_addr as u16;
        words[switch_marker_imm_idx + 1] = (switch_marker_addr >> 16) as u16;
        words[switch_marker_imm_idx + 2] = switch_marker_addr as u16;
        words[launch_marker_imm_idx + 1] = (launch_marker_addr >> 16) as u16;
        words[launch_marker_imm_idx + 2] = launch_marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        mem.write_u32(switch_marker_addr, 0);
        mem.write_u32(launch_marker_addr, 0);
        // tags: [NP_ENTRY, child_entry], [TAG_DONE(0), 0]
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        let parent_task = rt.current_task();
        let parent_task_patch_addr = entry + (parent_task_imm_idx as u32) * 2 + 2;
        rt.memory_mut()
            .write_u32(parent_task_patch_addr, parent_task);

        // Give the parent TF_SWITCH/TF_LAUNCH and real tc_Switch/
        // tc_Launch pointers -- the parent's own task struct, known and
        // writable before the run starts, unlike the child's.
        rt.memory_mut()
            .write_u8(parent_task + TC_FLAGS, TF_SWITCH | TF_LAUNCH);
        rt.memory_mut()
            .write_u32(parent_task + TC_SWITCH_OFFSET, switch_entry);
        rt.memory_mut()
            .write_u32(parent_task + TC_LAUNCH_OFFSET, launch_entry);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x2A,
            "the end-to-end CreateNewProc/Wait/Signal flow must still work \
             with tc_Switch/tc_Launch wired in"
        );
        assert_eq!(
            rt.memory().read_u32(switch_marker_addr),
            0x53,
            "tc_Switch must run when the parent loses the CPU (blocking in Wait)"
        );
        assert_eq!(
            rt.memory().read_u32(launch_marker_addr),
            0x4C,
            "tc_Launch must run when the parent gets the CPU back (the child \
             Signals and exits)"
        );
    }

    #[test]
    fn wait_on_nothing_pending_with_no_other_task_deadlocks_loudly() {
        // Issue #121: Wait now tries to block-and-switch before
        // failing, but with no other task ever created there is
        // nothing to switch to, so this must still fail loudly rather
        // than hang.
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 1 (nothing pending)
        words.push(0);
        words.push(1);
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait(1)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let err = rt.run(&mut out, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("would deadlock"),
            "expected a deadlock diagnostic, got: {msg}"
        );
    }

    // --- SetExcept ---

    #[test]
    fn set_except_returns_old_value_and_updates_masked_bits() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_d(0)); // D0 = 0xFF
        words.push(0);
        words.push(0xFF);
        words.push(move_imm_to_d(1)); // D1 = 0xFF (mask)
        words.push(0);
        words.push(0xFF);
        words.extend_from_slice(&jsr_disp16_a6(-312)); // SetExcept -> D0 = old (0)
        words.push(move_d0_to_d(2)); // D2 = old value (0)

        words.push(move_imm_to_d(0)); // D0 = 0
        words.push(0);
        words.push(0);
        words.push(move_imm_to_d(1)); // D1 = 0x0F
        words.push(0);
        words.push(0x0F);
        words.extend_from_slice(&jsr_disp16_a6(-312)); // SetExcept -> D0 = old (0xFF)
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, 0xFF, "second call's old value should be 0xFF");
        let task = rt.current_task();
        assert_eq!(rt.memory().read_u32(task + TC_SIGEXCEPT), 0xF0);
    }

    // --- CheckSignal (dos.library) ---

    #[test]
    fn check_signal_clears_and_returns_intersection() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        // SetSignal(0x30, 0x30) via exec.library requires A6 =
        // EXEC_LIBRARY_BASE; CheckSignal requires A6 = DOS_LIBRARY_BASE.
        // Set up exec.library A6, call SetSignal, then swap A6 to
        // dos.library for CheckSignal.
        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_d(0)); // D0 = 0x30
        words.push(0);
        words.push(0x30);
        words.push(move_imm_to_d(1)); // D1 = 0x30 (mask)
        words.push(0);
        words.push(0x30);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal

        words.extend_from_slice(&movea_dos_base_to_a6());
        words.push(move_imm_to_d(1)); // D1 = 0xF0 (mask; only 0x30 & 0xF0 = 0x30 hits)
        words.push(0);
        words.push(0xF0);
        words.extend_from_slice(&jsr_disp16_a6(-792)); // CheckSignal(0xF0) -> D0 = 0x30
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x30);

        let task = rt.current_task();
        assert_eq!(
            rt.memory().read_u32(task + TC_SIGRECVD),
            0,
            "CheckSignal should clear the bits it returned"
        );
    }

    #[test]
    fn check_signal_no_match_returns_zero_and_does_not_clear_other_bits() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_d(0)); // D0 = 0x01
        words.push(0);
        words.push(0x01);
        words.push(move_imm_to_d(1)); // D1 = 0x01
        words.push(0);
        words.push(0x01);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal(0x01, 0x01)

        words.extend_from_slice(&movea_dos_base_to_a6());
        words.push(move_imm_to_d(1)); // D1 = 0x02 (doesn't overlap 0x01)
        words.push(0);
        words.push(0x02);
        words.extend_from_slice(&jsr_disp16_a6(-792)); // CheckSignal(0x02) -> D0 = 0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
        let task = rt.current_task();
        assert_eq!(
            rt.memory().read_u32(task + TC_SIGRECVD),
            0x01,
            "an unmatched CheckSignal shouldn't touch bits outside its mask"
        );
    }

    // --- Host-break folding (set the atomic directly, per the task
    // brief -- no real signal is raised in these tests) ---

    #[test]
    fn pending_host_break_folds_into_check_signal() {
        let _guard = lock_host_break();
        let mut rt = dos_program(&{
            let mut words = Vec::new();
            words.push(move_imm_to_d(1)); // D1 = SIGBREAKF_CTRL_C
            words.push((SIGBREAKF_CTRL_C >> 16) as u16);
            words.push(SIGBREAKF_CTRL_C as u16);
            words.extend_from_slice(&jsr_disp16_a6(-792)); // CheckSignal
            words.push(RTS);
            words
        });
        // Opt in to the fold this test actually exercises (issue #210):
        // without this, `rt.run`'s dispatch loop no longer touches
        // PENDING_HOST_BREAK at all, and every other test module's own
        // Runtime::run calls can't clobber this one's flag either.
        rt.enable_host_break_folding();

        PENDING_HOST_BREAK.store(true, Ordering::SeqCst);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, SIGBREAKF_CTRL_C,
            "a pending host break should be folded into CheckSignal's result"
        );
        assert!(
            !PENDING_HOST_BREAK.load(Ordering::SeqCst),
            "folding should clear the pending flag"
        );
    }

    #[test]
    fn pending_host_break_folds_into_wait() {
        let _guard = lock_host_break();
        let mut rt = exec_program(&{
            let mut words = Vec::new();
            words.push(move_imm_to_d(0)); // D0 = SIGBREAKF_CTRL_C
            words.push((SIGBREAKF_CTRL_C >> 16) as u16);
            words.push(SIGBREAKF_CTRL_C as u16);
            words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
            words.push(RTS);
            words
        });
        // See the opt-in comment in
        // pending_host_break_folds_into_check_signal above.
        rt.enable_host_break_folding();

        PENDING_HOST_BREAK.store(true, Ordering::SeqCst);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, SIGBREAKF_CTRL_C);
    }

    #[test]
    fn no_pending_break_leaves_check_signal_unaffected() {
        // lock_host_break() already clears the flag on entry.
        let _guard = lock_host_break();
        let mut rt = dos_program(&{
            let mut words = Vec::new();
            words.push(move_imm_to_d(1));
            words.push((SIGBREAKF_CTRL_C >> 16) as u16);
            words.push(SIGBREAKF_CTRL_C as u16);
            words.extend_from_slice(&jsr_disp16_a6(-792));
            words.push(RTS);
            words
        });
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    #[test]
    fn install_host_break_handler_is_a_no_op_when_called_without_a_signal() {
        // Just exercises the function for coverage -- doesn't (and
        // can't, without actually raising a signal, which would upset
        // the test runner) assert anything about delivery.
        install_host_break_handler();
    }

    // --- StackSwap ---

    /// Swaps to a heap-adjacent (but manually placed, not
    /// `GuestHeap`-tracked) new stack region, makes a real library call
    /// (`PutStr`) while running on it, swaps back to the original stack,
    /// and exits normally -- proving both the stack switch and continued
    /// correct execution (including the generic post-dispatch `rts`
    /// mechanism) survive a `StackSwap` round trip. See the module docs'
    /// "`StackSwap`" section for why the handler has to push the return
    /// address onto the new stack itself.
    #[test]
    fn stack_swap_switches_stack_survives_a_library_call_then_swaps_back() {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.extend_from_slice(&movea_exec_base_to_a6());

        words.push(move_imm_to_a(0)); // A0 = struct_addr (patched below)
        let a0_patch_1 = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-732)); // StackSwap -- switch

        words.extend_from_slice(&movea_dos_base_to_a6());
        words.push(move_imm_to_d(1)); // D1 = str_addr (patched below)
        let d1_patch = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-948)); // PutStr, on the new stack

        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_a(0)); // A0 = struct_addr again (patched below)
        let a0_patch_2 = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-732)); // StackSwap -- swap back

        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        // Place the string, the StackSwapStruct, and the new stack
        // region at fixed offsets past the code -- deliberately *not*
        // GuestHeap-tracked (nothing in this test calls AllocMem/
        // AllocVec), with `load_end` set past all of them so the real
        // heap (task struct + command-line buffer) never overlaps.
        let code_len = words.len() as u32 * 2;
        let str_addr = entry + code_len;
        let struct_addr = str_addr + 8;
        let new_stack_block = struct_addr + 32;
        let new_stack_size = 0x1000u32;
        let new_stack_top = new_stack_block + new_stack_size;
        let load_end = new_stack_top;

        words[a0_patch_1] = (struct_addr >> 16) as u16;
        words[a0_patch_1 + 1] = struct_addr as u16;
        words[d1_patch] = (str_addr >> 16) as u16;
        words[d1_patch + 1] = str_addr as u16;
        words[a0_patch_2] = (struct_addr >> 16) as u16;
        words[a0_patch_2 + 1] = struct_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        write_c_string(&mut mem, str_addr, b"hi");
        // struct StackSwapStruct { stk_Lower, stk_Upper, stk_Pointer }
        mem.write_u32(struct_addr, new_stack_block);
        mem.write_u32(struct_addr + 4, new_stack_top);
        mem.write_u32(struct_addr + 8, new_stack_top);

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
        let original_lower = rt.memory().read_u32(task + TC_SPLOWER);
        let original_upper = rt.memory().read_u32(task + TC_SPUPPER);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(code, 0);
        assert_eq!(
            out, b"hi",
            "PutStr should have run correctly while on the swapped-to stack"
        );
        assert_eq!(
            rt.memory().read_u32(task + TC_SPLOWER),
            original_lower,
            "tc_SPLower should be restored by the second StackSwap"
        );
        assert_eq!(
            rt.memory().read_u32(task + TC_SPUPPER),
            original_upper,
            "tc_SPUpper should be restored by the second StackSwap"
        );
    }

    /// A single `StackSwap` (no swap-back) immediately updates
    /// `tc_SPLower`/`tc_SPUpper` to the new stack's bounds -- checked
    /// directly, without going back through a second `StackSwap`, by
    /// pre-arranging the exit sentinel at the top of the new stack so
    /// the guest's own final `rts` (on the new stack) still lands
    /// cleanly on [`EXIT_STUB_ADDR`].
    #[test]
    fn stack_swap_updates_tc_sp_lower_upper_immediately() {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_a(0)); // A0 = struct_addr (patched below)
        let a0_patch = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-732)); // StackSwap
        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        let code_len = words.len() as u32 * 2;
        let struct_addr = entry + code_len;
        let new_stack_block = struct_addr + 32;
        let new_stack_size = 0x1000u32;
        let new_stack_top = new_stack_block + new_stack_size;
        // Leave margin past new_stack_top before the heap starts: its
        // first allocation (the fake current task struct) would
        // otherwise land exactly at new_stack_top and zero it, wiping
        // out the exit sentinel this test pre-writes there below.
        let load_end = new_stack_top + 0x200;

        words[a0_patch] = (struct_addr >> 16) as u16;
        words[a0_patch + 1] = struct_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(struct_addr, new_stack_block); // stk_Lower
        mem.write_u32(struct_addr + 4, new_stack_top); // stk_Upper
        mem.write_u32(struct_addr + 8, new_stack_top); // stk_Pointer
        // The guest's own final `rts` (executed for real by the CPU,
        // not by Runtime::run's synthetic post-handler one) will pop
        // whatever is at the top of the *new* stack once StackSwap's
        // own synthetic rts has run -- pre-arrange the exit sentinel
        // there since this test deliberately never swaps back to the
        // original stack (which is where the sentinel normally lives).
        mem.write_u32(new_stack_top, EXIT_STUB_ADDR);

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

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);

        let task = rt.current_task();
        assert_eq!(rt.memory().read_u32(task + TC_SPLOWER), new_stack_block);
        assert_eq!(rt.memory().read_u32(task + TC_SPUPPER), new_stack_top);
    }

    /// Builds a program that calls `StackSwap` once on a `StackSwapStruct`
    /// at a fixed address, with `init_struct` free to fill in a
    /// deliberately invalid `stk_Lower`/`stk_Upper`/`stk_Pointer` before
    /// the run -- for the sanity-check regression tests below. Feedback
    /// from a separate tool built on this runtime: a corrupted or
    /// never-initialized `StackSwapStruct` otherwise runs on silently
    /// until the failure surfaces as something far removed from this call
    /// site (most often `EmptyContinuationStack`), rather than failing
    /// loudly right here.
    fn run_stack_swap_with_struct(
        init_struct: impl FnOnce(&mut FlatMemory, u32),
    ) -> crate::dispatch::RuntimeError {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_a(0)); // A0 = struct_addr (patched below)
        let a0_patch = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-732)); // StackSwap
        words.push(RTS);

        let code_len = words.len() as u32 * 2;
        let struct_addr = entry + code_len;
        let load_end = struct_addr + 32;

        words[a0_patch] = (struct_addr >> 16) as u16;
        words[a0_patch + 1] = struct_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        init_struct(&mut mem, struct_addr);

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

        let mut out = Vec::new();
        rt.run(&mut out, None)
            .expect_err("StackSwap with an invalid StackSwapStruct should fail loudly")
    }

    fn assert_stack_swap_failed(err: crate::dispatch::RuntimeError) {
        match err {
            crate::dispatch::RuntimeError::Dispatch(DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                ..
            }) => {
                assert_eq!(library, "exec.library");
                assert_eq!(lvo, -732);
                assert_eq!(handler_name, "StackSwap");
            }
            other => panic!("expected HandlerFailed, got {other:?}"),
        }
    }

    #[test]
    fn stack_swap_rejects_inverted_bounds() {
        let err = run_stack_swap_with_struct(|mem, struct_addr| {
            // stk_Lower > stk_Upper: never produced by a correctly
            // initialized struct.
            mem.write_u32(struct_addr, 0x5000); // stk_Lower
            mem.write_u32(struct_addr + 4, 0x4000); // stk_Upper
            mem.write_u32(struct_addr + 8, 0x4800); // stk_Pointer
        });
        assert_stack_swap_failed(err);
    }

    #[test]
    fn stack_swap_rejects_pointer_outside_its_own_bounds() {
        let err = run_stack_swap_with_struct(|mem, struct_addr| {
            mem.write_u32(struct_addr, 0x4000); // stk_Lower
            mem.write_u32(struct_addr + 4, 0x5000); // stk_Upper
            mem.write_u32(struct_addr + 8, 0x6000); // stk_Pointer, past stk_Upper
        });
        assert_stack_swap_failed(err);
    }

    #[test]
    fn stack_swap_rejects_a_pointer_with_no_room_for_the_return_address() {
        let err = run_stack_swap_with_struct(|mem, struct_addr| {
            mem.write_u32(struct_addr, 0x4000); // stk_Lower
            mem.write_u32(struct_addr + 4, 0x5000); // stk_Upper
            mem.write_u32(struct_addr + 8, 0x4000); // stk_Pointer == stk_Lower: no room to push
        });
        assert_stack_swap_failed(err);
    }

    // --- Forbid/Permit ---

    #[test]
    fn forbid_then_permit_is_a_harmless_no_op() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.extend_from_slice(&jsr_disp16_a6(-132)); // Forbid
        words.extend_from_slice(&jsr_disp16_a6(-138)); // Permit
        words.push(0x7000 | 0x2A); // moveq #42,d0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 42,
            "Forbid/Permit should leave D0 untouched by anyone else"
        );
    }

    // --- Disable/Enable ---

    #[test]
    fn disable_then_enable_is_a_harmless_no_op() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.extend_from_slice(&jsr_disp16_a6(-120)); // Disable
        words.extend_from_slice(&jsr_disp16_a6(-126)); // Enable
        words.push(0x7000 | 0x2A); // moveq #42,d0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 42,
            "Disable/Enable should leave D0 untouched by anyone else"
        );
    }

    #[test]
    fn nested_disable_enable_pairs_do_not_fail() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        // Mimic a guest nesting Disable/Forbid critical sections, e.g.
        // Disable(); Forbid(); ...; Permit(); Enable();
        words.extend_from_slice(&jsr_disp16_a6(-120)); // Disable
        words.extend_from_slice(&jsr_disp16_a6(-120)); // Disable (nested)
        words.extend_from_slice(&jsr_disp16_a6(-132)); // Forbid
        words.extend_from_slice(&jsr_disp16_a6(-138)); // Permit
        words.extend_from_slice(&jsr_disp16_a6(-126)); // Enable
        words.extend_from_slice(&jsr_disp16_a6(-126)); // Enable (matching)
        words.push(0x7000 | 0x2A); // moveq #42,d0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 42, "nested Disable/Enable pairs should not fail");
    }

    // --- OpenDevice ---

    #[test]
    fn open_device_always_fails_with_ioerr_openfail() {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"some-other.device\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = name (patched below)
        let name_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7000); // moveq #0,d0 (unit)
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        let ioreq_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice
        words.push(RTS);

        let name_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        words[name_idx] = (name_addr >> 16) as u16;
        words[name_idx + 1] = name_addr as u16;
        words[ioreq_idx] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx + 1] = ioreq_addr as u16;

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..32 {
            mem.write_u8(ioreq_addr + i, 0);
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: ioreq_addr + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, crate::execio::IOERR_OPENFAIL as i32);
        assert_eq!(
            rt.memory().read_u8(ioreq_addr + IO_ERROR_OFFSET),
            crate::execio::IOERR_OPENFAIL as u8
        );
    }

    // --- timer.device: OpenDevice/DoIO ---

    /// Builds and runs: `OpenDevice("timer.device", 0, ioreq, 0)`, then
    /// (if `command` is `Some`) sets `io_Command`/`tr_time` on the same
    /// `ioreq` and calls `DoIO(ioreq)`. Returns the exit code (`D0` at
    /// the final `RTS`, i.e. `DoIO`'s `io_Error` if a command was run,
    /// or `OpenDevice`'s own result otherwise) and the `Runtime` for
    /// inspecting `ioreq`'s final contents.
    fn run_open_timer_device_and_do_io(
        command: Option<(u16, u32, u32)>,
    ) -> (i32, Runtime<M68kCpu>, u32) {
        run_open_timer_unit_and_do_io(0, command)
    }

    /// [`run_open_timer_device_and_do_io`] for timer unit `unit`.
    fn run_open_timer_unit_and_do_io(
        unit: u16,
        command: Option<(u16, u32, u32)>,
    ) -> (i32, Runtime<M68kCpu>, u32) {
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = name (patched below)
        let name_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7000 | unit); // moveq #unit,d0
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        let ioreq_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice
        if command.is_some() {
            words.push(move_imm_to_a(1)); // A1 = ioreq again
            words.push(0); // patched to the same value below
            words.push(0);
            words.extend_from_slice(&jsr_disp16_a6(-456)); // DoIO
        }
        words.push(RTS);

        let name_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        words[name_idx] = (name_addr >> 16) as u16;
        words[name_idx + 1] = name_addr as u16;
        words[ioreq_idx] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx + 1] = ioreq_addr as u16;
        if command.is_some() {
            // ioreq_idx/+1 (OpenDevice's A1 immediate) -> +2 moveq d1 ->
            // +3/+4 OpenDevice's jsr -> +5 DoIO's move_imm_to_a(1)
            // opcode -> +6/+7 its immediate, the one patched here.
            let a1_again_idx = ioreq_idx + 6;
            words[a1_again_idx] = (ioreq_addr >> 16) as u16;
            words[a1_again_idx + 1] = ioreq_addr as u16;
        }

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..40 {
            mem.write_u8(ioreq_addr + i, 0);
        }
        if let Some((cmd, secs, micro)) = command {
            mem.write_u16(ioreq_addr + IO_COMMAND_OFFSET, cmd);
            mem.write_u32(ioreq_addr + TR_TIME_SECS_OFFSET, secs);
            mem.write_u32(ioreq_addr + TR_TIME_MICRO_OFFSET, micro);
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: ioreq_addr + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        (code, rt, ioreq_addr)
    }

    #[test]
    fn task_exit_wakes_a_task_blocked_only_on_a_pending_timer() {
        // Issue #237, sub-problem #2 follow-up, found by codewiz: a
        // CreateNewProc child falling off the end (task_exit_stub_
        // handler -> terminate_current) used to fail outright if the
        // only other task was blocked in Wait purely on a still-
        // pending TR_ADDREQUEST's signal -- `pick_ready` only ever
        // looks for `Ready` tasks, and a timer's wake is never that
        // until it actually fires. The parent genuinely isn't
        // deadlocked here (the timer would wake it on its own even if
        // the child never exited), so the child falling off first
        // must not report one either -- same "fire the only future
        // event left" fix as wait_handler's own retry loop, just on
        // the other side of the exact same race. (The fix itself
        // landed in #241; this is the dedicated regression test for
        // it #241 didn't add.)
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = movea_dos_base_to_a6().to_vec();
        let tags_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

        words.extend_from_slice(&movea_exec_base_to_a6());
        let name_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = name (patched below)
        words.push(0);
        words.push(0);
        words.push(0x7000); // moveq #0,d0 (unit)
        let ioreq_idx1 = words.len();
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice

        let ioreq_idx2 = words.len();
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-462)); // SendIO

        words.push(move_imm_to_d(0)); // D0 = the reply port's signal bit
        words.push(0);
        words.push(0x0010); // bit 4 -> 0x10
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait

        let marker_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker (patched below)
        words.push(0);
        words.push(0);
        words.push(move_d0_to_a_indirect(0)); // *marker = D0 (Wait's result)
        words.push(RTS);

        // --- child: immediately falls off into the task-exit stub,
        // without ever signalling the parent -- only the timer is left.
        let child_entry = entry + (words.len() as u32) * 2;
        words.push(RTS);

        let code_end = entry + (words.len() as u32) * 2;
        let name_addr = code_end + 16;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        let reply_port_addr = ioreq_addr + 64;
        let marker_addr = reply_port_addr + 64;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[tags_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_idx + 2] = tags_addr as u16;
        words[name_idx + 1] = (name_addr >> 16) as u16;
        words[name_idx + 2] = name_addr as u16;
        words[ioreq_idx1 + 1] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx1 + 2] = ioreq_addr as u16;
        words[ioreq_idx2 + 1] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx2 + 2] = ioreq_addr as u16;
        words[marker_idx + 1] = (marker_addr >> 16) as u16;
        words[marker_idx + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..64 {
            mem.write_u8(ioreq_addr + i, 0);
            mem.write_u8(reply_port_addr + i, 0);
        }
        mem.write_u32(marker_addr, 0);
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

        crate::execlist::init_list_header(&mut mem, reply_port_addr + crate::execlist::MP_MSGLIST);
        mem.write_u8(reply_port_addr + crate::execlist::MP_SIGBIT, 4);
        mem.write_u16(ioreq_addr + IO_COMMAND_OFFSET, TR_ADDREQUEST);
        mem.write_u32(ioreq_addr + crate::execlist::MN_REPLYPORT, reply_port_addr);
        // Short but real -- PendingTimers::fire_earliest genuinely
        // sleeps out the remaining duration now (see the previous
        // test's doc), so this doesn't need to be long to prove
        // anything; it just needs to actually complete.
        mem.write_u32(ioreq_addr + TR_TIME_SECS_OFFSET, 0);
        mem.write_u32(ioreq_addr + TR_TIME_MICRO_OFFSET, 50_000);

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
        let parent_task = rt.current_task();
        rt.memory_mut()
            .write_u32(reply_port_addr + crate::execlist::MP_SIGTASK, parent_task);

        let started = std::time::Instant::now();
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("the parent must resume once the child exits, not deadlock");
        let elapsed = started.elapsed();

        assert_eq!(
            code, 0x10,
            "the parent's Wait should resume with the timer's own bit satisfied"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "should resolve well within a couple of seconds for a 50ms request -- \
             took {elapsed:?}"
        );
    }

    #[test]
    fn a_pending_timer_request_completes_on_time_during_another_tasks_delay() {
        // codewiz's issue #254 "delay-time.c" repro: a real pending
        // timer request in one task must still complete on its own
        // schedule even while a *different* task is blocked in
        // `Delay` for much longer -- before this fix, `Delay` was a
        // flat host sleep that gave nothing else (including
        // `PendingTimers`' own bookkeeping) a chance to run, so the
        // parent's 50ms timer request would only have completed once
        // the child's much longer Delay finished.
        //
        // Parent: OpenDevice+SendIO a short (50ms) real timer request,
        // spawn a child that immediately Delays for far longer
        // (500ms), then Wait on the request's own reply-port signal.
        // With the fix, the parent's Wait resolves around 50ms (the
        // timer firing wakes it while the child is still deep in its
        // own Delay); measuring total elapsed time well under the
        // child's 500ms distinguishes this from the pre-fix behavior.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = movea_exec_base_to_a6().to_vec();
        let name_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = name (patched below)
        words.push(0);
        words.push(0);
        words.push(0x7000); // moveq #0,d0 (unit)
        let ioreq_idx1 = words.len();
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice

        let ioreq_idx2 = words.len();
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-462)); // SendIO

        words.extend_from_slice(&movea_dos_base_to_a6());
        let tags_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = tags (patched below)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc

        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_d(0)); // D0 = the reply port's signal bit
        words.push(0);
        words.push(0x0010); // bit 4 -> 0x10
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait

        let marker_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker (patched below)
        words.push(0);
        words.push(0);
        words.push(move_d0_to_a_indirect(0)); // *marker = D0 (Wait's result)
        words.push(RTS);

        // --- child: Delay(25) [500ms], far longer than the parent's
        // own 50ms timer request, then fall off the end ---
        let child_entry = entry + (words.len() as u32) * 2;
        words.extend_from_slice(&movea_dos_base_to_a6());
        words.push(move_imm_to_d(1)); // D1 = 25 ticks (500ms)
        words.push(0);
        words.push(25);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // Delay
        words.push(RTS);

        let code_end = entry + (words.len() as u32) * 2;
        let name_addr = code_end + 16;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        let reply_port_addr = ioreq_addr + 64;
        let marker_addr = reply_port_addr + 64;
        let tags_addr = marker_addr + 16;
        let load_end = tags_addr + 32;

        words[name_idx + 1] = (name_addr >> 16) as u16;
        words[name_idx + 2] = name_addr as u16;
        words[ioreq_idx1 + 1] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx1 + 2] = ioreq_addr as u16;
        words[ioreq_idx2 + 1] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx2 + 2] = ioreq_addr as u16;
        words[tags_idx + 1] = (tags_addr >> 16) as u16;
        words[tags_idx + 2] = tags_addr as u16;
        words[marker_idx + 1] = (marker_addr >> 16) as u16;
        words[marker_idx + 2] = marker_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..64 {
            mem.write_u8(ioreq_addr + i, 0);
            mem.write_u8(reply_port_addr + i, 0);
        }
        mem.write_u32(marker_addr, 0);
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

        crate::execlist::init_list_header(&mut mem, reply_port_addr + crate::execlist::MP_MSGLIST);
        mem.write_u8(reply_port_addr + crate::execlist::MP_SIGBIT, 4);
        mem.write_u16(ioreq_addr + IO_COMMAND_OFFSET, TR_ADDREQUEST);
        mem.write_u32(ioreq_addr + crate::execlist::MN_REPLYPORT, reply_port_addr);
        mem.write_u32(ioreq_addr + TR_TIME_SECS_OFFSET, 0);
        mem.write_u32(ioreq_addr + TR_TIME_MICRO_OFFSET, 50_000); // 50ms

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
        let parent_task = rt.current_task();
        rt.memory_mut()
            .write_u32(reply_port_addr + crate::execlist::MP_SIGTASK, parent_task);

        let started = std::time::Instant::now();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let elapsed = started.elapsed();

        assert_eq!(
            code, 0x10,
            "the parent's Wait should resume with the timer's own bit satisfied"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "the 50ms timer request must complete on its own schedule, not wait for the \
             child's unrelated 500ms Delay to finish first -- took {elapsed:?}"
        );
    }

    #[test]
    fn pending_timers_push_replaces_a_duplicate_ioreq_without_double_linking() {
        // Code review finding: SendIO on an ioreq that's still pending
        // (never WaitIO/CheckIO/AbortIO'd) used to add a second
        // PendingTimer entry for the same address. Both would
        // eventually fire and double-link the same message Node onto
        // its reply port. push must replace, not duplicate.
        let mut timers = PendingTimers::new();
        let deadline1 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(20);
        timers.push(0x1500, deadline1, 0x1000);
        timers.push(0x1500, deadline2, 0x1000);
        assert_eq!(
            timers.entries.len(),
            1,
            "push must replace, not duplicate, a still-pending ioreq"
        );
    }

    #[test]
    fn pending_timers_remove_owned_by_drops_only_the_exiting_tasks_entries() {
        // Code review finding: a task falling off its NP_Entry while
        // it still had a pending SendIO left that entry dangling,
        // tracked only by the raw ioreq address -- liable to fire
        // later against whatever a future allocation reuses that
        // address for. task_exit_stub_handler now drops its own
        // task's entries without completing them; a different task's
        // entries must be left alone.
        let mut timers = PendingTimers::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        timers.push(0x1500, deadline, 0x1000);
        timers.push(0x1600, deadline, 0x2000);
        timers.remove_owned_by(0x1000);
        assert!(
            timers.request_deadline(0x1500).is_none(),
            "the exiting task's own entry must be dropped"
        );
        assert!(
            timers.request_deadline(0x1600).is_some(),
            "a different task's entry must be untouched"
        );
    }

    /// A timer request freed while it is still counting down leaves no entry to
    /// fire against whatever is allocated there next, however it is freed
    /// (`FreeMem` always did): `DeleteIORequest` is the usual way, and
    /// `FreePooled` is another (issue #655).
    #[test]
    fn a_timer_request_freed_by_other_calls_than_freemem_is_dropped() {
        for (free_lvo, via_pool) in [(-660, false), (-714, true)] {
            let entry = TRAP_TABLE_END;
            let name = b"timer.device\0";
            let mut words = movea_exec_base_to_a6().to_vec();
            let patch_at = |words: &mut Vec<u16>, reg: u16| -> usize {
                words.push(move_imm_to_a(reg));
                words.push(0);
                words.push(0);
                words.len() - 2
            };
            let name_at = patch_at(&mut words, 0); // A0 = name
            words.push(0x7000); // moveq #0,d0 (unit)
            let open_ioreq_at = patch_at(&mut words, 1); // A1 = ioreq
            words.push(0x7200); // moveq #0,d1 (flags)
            words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice
            let send_at = patch_at(&mut words, 1); // A1 = ioreq
            words.extend_from_slice(&jsr_disp16_a6(-462)); // SendIO
            if via_pool {
                words.push(move_imm_to_a(0)); // A0 = pool handle (unused by FreePooled)
                words.push(0);
                words.push(0);
            }
            let free_at = patch_at(&mut words, if via_pool { 1 } else { 0 });
            if via_pool {
                words.push(0x7040); // moveq #64,d0 (the block's size)
            }
            words.extend_from_slice(&jsr_disp16_a6(free_lvo));
            words.push(RTS);

            let name_addr = entry + words.len() as u32 * 2;
            let mut rt = Runtime::new(
                M68kCpu::new(),
                FlatMemory::new(0x2_0000),
                StartConfig {
                    entry,
                    load_end: name_addr + 16,
                    args: Vec::new(),
                    ..StartConfig::default()
                },
            );
            let (heap, mem) = rt.heap_and_memory_mut();
            let ioreq = if via_pool {
                heap.alloc_aligned_for(mem, 64, 64, 0, 8).unwrap()
            } else {
                heap.alloc(mem, 64).unwrap()
            };
            for i in 0..64 {
                mem.write_u8(ioreq + i, 0);
            }
            let reply_port = heap.alloc(mem, 64).unwrap();
            for i in 0..64 {
                mem.write_u8(reply_port + i, 0);
            }
            crate::execlist::init_list_header(mem, reply_port + crate::execlist::MP_MSGLIST);
            mem.write_u8(reply_port + crate::execlist::MP_SIGBIT, 4);
            mem.write_u16(ioreq + IO_COMMAND_OFFSET, TR_ADDREQUEST);
            mem.write_u32(ioreq + crate::execlist::MN_REPLYPORT, reply_port);
            mem.write_u32(ioreq + TR_TIME_SECS_OFFSET, 30); // far in the future
            for (at, value) in [
                (name_at, name_addr),
                (open_ioreq_at, ioreq),
                (send_at, ioreq),
                (free_at, ioreq),
            ] {
                words[at] = (value >> 16) as u16;
                words[at + 1] = value as u16;
            }
            load_words(mem, entry, &words);
            crate::guestmem::write_c_string(mem, name_addr, name);
            let task = rt.current_task();
            rt.memory_mut()
                .write_u32(reply_port + crate::execlist::MP_SIGTASK, task);

            rt.run(&mut Vec::new(), None).expect("run should succeed");
            assert!(
                !rt.has_pending_timer(ioreq),
                "lvo {free_lvo}: the freed request's timer entry is gone"
            );
        }
    }

    /// `RemTask(other)` ends a synchronous `SystemTagList` that waits for the
    /// removed task, as the task ending would, with `RETURN_FAIL`.
    #[test]
    fn end_dos_waits_on_gives_a_waiting_caller_the_code_and_wakes_it() {
        let mut dos = crate::dosfile::DosState::new(None);
        let mut tasks = crate::taskswitch::TaskScheduler::new(0x1000);
        dos.system_waits.insert(
            7,
            crate::dosfile::SystemWait {
                child: 0x2000,
                wait_id: 7,
                code: None,
            },
        );
        dos.system_waits.insert(
            8,
            crate::dosfile::SystemWait {
                child: 0x3000,
                wait_id: 8,
                code: None,
            },
        );
        end_dos_waits_on(&mut dos, &mut tasks, 0x2000, 20);
        assert_eq!(dos.system_waits[&7].code, Some(20));
        assert_eq!(
            dos.system_waits[&8].code, None,
            "another child's wait is left"
        );
    }

    /// Memory freed with a request in it, the request being a field of a larger
    /// structure, drops the entry.
    #[test]
    fn pending_timers_remove_within_drops_a_request_inside_a_freed_block() {
        let mut timers = PendingTimers::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        timers.push(0x1500, deadline, 0x1000);
        timers.push(0x1540, deadline, 0x1000);
        timers.push(0x1600, deadline, 0x1000);
        assert!(timers.remove_within(0x1500, 0x80));
        assert!(timers.request_deadline(0x1500).is_none(), "the first byte");
        assert!(timers.request_deadline(0x1540).is_none(), "inside");
        assert!(timers.request_deadline(0x1600).is_some(), "outside");
        assert!(!timers.remove_within(0x1500, 0x80), "nothing left to drop");
    }

    #[test]
    fn pending_timers_remove_drops_a_still_pending_entry_by_exact_address() {
        // The same primitive FreeMem now calls (execmem::
        // free_mem_handler) so a still-pending SendIO's backing memory
        // being freed doesn't leave a dangling PendingTimers entry.
        let mut timers = PendingTimers::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        timers.push(0x1500, deadline, 0x1000);
        assert!(timers.remove(0x1500));
        assert!(timers.request_deadline(0x1500).is_none());
    }

    #[test]
    fn send_io_add_request_completes_via_wait_without_blocking_the_host() {
        // Issue #237, sub-problem #2: SendIO(TR_ADDREQUEST) must return
        // immediately (not block this whole single-threaded runtime in
        // a host sleep -- that would defeat the entire point of racing
        // a timer against some other signal in a later Wait). The
        // later Wait() on the reply port's own signal bit must then
        // actually see it complete, which (nothing else is runnable
        // here) goes through PendingTimers::fire_earliest's own real
        // sleep until the deadline -- found missing by codewiz: firing
        // instantly regardless of the real deadline made a timed wait
        // measure ~0ms elapsed whenever nothing else was ever going to
        // be Ready (the common case for a single pthread using a timed
        // wait as a plain delay). So this asserts two different things
        // about elapsed time, via the trace callback's per-dispatch
        // timestamps: SendIO's own dispatch returns near-instantly
        // (proving it isn't the one blocking), while Wait's dispatch
        // -- whose entire sleep happens before it returns, hence before
        // its own trace event fires -- takes roughly the full requested
        // duration (proving the sleep happened there, for real, and
        // wasn't skipped).
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = name (patched below)
        let name_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7000); // moveq #0,d0 (unit)
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        let ioreq_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice

        words.push(move_imm_to_a(1)); // A1 = ioreq, for SendIO
        let a1_sendio_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-462)); // SendIO

        words.push(move_imm_to_d(0)); // D0 = the reply port's signal bit
        words.push(0);
        words.push(0x0010); // bit 4 -> 0x10
        words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait

        let marker_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = marker (patched below)
        words.push(0);
        words.push(0);
        words.push(move_d0_to_a_indirect(0)); // *marker = D0 (Wait's result)
        words.push(RTS);

        let name_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        let reply_port_addr = ioreq_addr + 64;
        let marker_addr = reply_port_addr + 64;
        let load_end = marker_addr + 16;

        words[name_idx] = (name_addr >> 16) as u16;
        words[name_idx + 1] = name_addr as u16;
        words[ioreq_idx] = (ioreq_addr >> 16) as u16;
        words[ioreq_idx + 1] = ioreq_addr as u16;
        words[a1_sendio_idx] = (ioreq_addr >> 16) as u16;
        words[a1_sendio_idx + 1] = ioreq_addr as u16;
        words[marker_idx + 1] = (marker_addr >> 16) as u16;
        words[marker_idx + 2] = marker_addr as u16;

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..64 {
            mem.write_u8(ioreq_addr + i, 0);
            mem.write_u8(reply_port_addr + i, 0);
        }
        mem.write_u32(marker_addr, 0);

        // The timerequest's mn_ReplyPort, built by hand exactly like
        // real pthread/newlib code would (a real AllocSignal'd bit, a
        // real owning task) rather than via CreateMsgPort (whose
        // placeholder mp_SigBit, per crate::execlist's module doc,
        // isn't meant to be a real one).
        crate::execlist::init_list_header(&mut mem, reply_port_addr + crate::execlist::MP_MSGLIST);
        mem.write_u8(reply_port_addr + crate::execlist::MP_SIGBIT, 4);

        let io_command_addr = ioreq_addr + IO_COMMAND_OFFSET;
        mem.write_u16(io_command_addr, TR_ADDREQUEST);
        mem.write_u32(ioreq_addr + crate::execlist::MN_REPLYPORT, reply_port_addr);
        // A short-but-measurable real duration: long enough that an
        // instantly-fired timer (0ms elapsed) and a genuinely-slept
        // one (~this long) are unambiguously distinguishable, short
        // enough not to slow the test suite down noticeably.
        const REQUESTED_MS: u64 = 200;
        mem.write_u32(ioreq_addr + TR_TIME_SECS_OFFSET, 0);
        mem.write_u32(
            ioreq_addr + TR_TIME_MICRO_OFFSET,
            (REQUESTED_MS * 1000) as u32,
        );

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
        let parent_task = rt.current_task();
        rt.memory_mut()
            .write_u32(reply_port_addr + crate::execlist::MP_SIGTASK, parent_task);

        let started = std::time::Instant::now();
        let mut send_io_elapsed = None;
        let mut wait_elapsed = None;
        let mut out = Vec::new();
        let code = rt
            .run(
                &mut out,
                Some(&mut |ev: &TraceEvent| match ev.handler_name.as_str() {
                    "SendIO" => send_io_elapsed = Some(started.elapsed()),
                    "Wait" => wait_elapsed = Some(started.elapsed()),
                    _ => {}
                }),
            )
            .expect("run should succeed");

        let send_io_elapsed = send_io_elapsed.expect("SendIO should have been dispatched");
        let wait_elapsed = wait_elapsed.expect("Wait should have been dispatched");

        assert_eq!(
            code, 0x10,
            "exit code is whatever D0 held at RTS -- Wait's own return value, since \
             nothing overwrites D0 between Wait and the marker write"
        );
        assert_eq!(
            rt.memory().read_u32(marker_addr),
            0x10,
            "Wait(0x10) should return with the timer's own signal bit satisfied"
        );
        assert!(
            send_io_elapsed < std::time::Duration::from_millis(50),
            "SendIO(TR_ADDREQUEST) must return near-instantly, not block the host for \
             anywhere close to the requested {REQUESTED_MS}ms -- took {send_io_elapsed:?}"
        );
        assert!(
            wait_elapsed >= std::time::Duration::from_millis(REQUESTED_MS)
                && wait_elapsed < std::time::Duration::from_secs(2),
            "Wait's pending-timer fallback must actually sleep for the real remaining \
             duration once nothing else is runnable, not fire the timer instantly -- \
             took {wait_elapsed:?} for a {REQUESTED_MS}ms request"
        );
    }

    /// `OpenDevice(timer.device)`, `SendIO(TR_ADDREQUEST, requested_ms)`
    /// on a request whose reply port is built by hand (a real signal bit
    /// 4, owned by the main task), then optionally `AbortIO` and
    /// `WaitIO`; exits with `WaitIO`'s `D0` (`io_Error`) if it ran. With
    /// `child_aborts` a `CreateNewProc` child, started after the `SendIO`,
    /// does the `AbortIO` instead of the main task. Returns the exit code, the runtime, the ioreq and port addresses
    /// and how long the `WaitIO` dispatch took (`None` without one).
    fn run_send_io_abort_wait_io(
        requested_ms: u32,
        abort: bool,
        wait_io: bool,
        child_aborts: bool,
    ) -> (i32, Runtime<M68kCpu>, u32, u32, Option<std::time::Duration>) {
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = name (patched below)
        let name_idx = words.len();
        words.extend_from_slice(&[0, 0]);
        words.push(0x7000); // moveq #0,d0 (unit)
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        let mut ioreq_idxs = vec![words.len()];
        words.extend_from_slice(&[0, 0]);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice
        let mut tags_idx = None;
        for (call, wanted) in [(-462, true), (-480, abort), (-474, wait_io)] {
            if !wanted {
                continue;
            }
            if call == -474 && child_aborts {
                words.extend_from_slice(&movea_dos_base_to_a6());
                words.push(0x223C); // move.l #imm32,D1 = tags (patched below)
                tags_idx = Some(words.len());
                words.extend_from_slice(&[0, 0]);
                words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc
                words.extend_from_slice(&movea_exec_base_to_a6());
            }
            words.push(move_imm_to_a(1)); // A1 = ioreq
            ioreq_idxs.push(words.len());
            words.extend_from_slice(&[0, 0]);
            words.extend_from_slice(&jsr_disp16_a6(call)); // SendIO/AbortIO/WaitIO
        }
        words.push(RTS); // exit code = D0 (WaitIO's io_Error, if it ran)
        // The child: AbortIO(ioreq), then off the end into the task-exit stub.
        let child_idx = words.len();
        if child_aborts {
            words.extend_from_slice(&movea_exec_base_to_a6());
            words.push(move_imm_to_a(1)); // A1 = ioreq
            ioreq_idxs.push(words.len());
            words.extend_from_slice(&[0, 0]);
            words.extend_from_slice(&jsr_disp16_a6(-480)); // AbortIO
            words.push(RTS); // -> TASK_EXIT_STUB_ADDR
        }

        let name_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        let reply_port_addr = ioreq_addr + 64;
        let tags_addr = reply_port_addr + 64;
        let load_end = tags_addr + 32;
        words[name_idx] = (name_addr >> 16) as u16;
        words[name_idx + 1] = name_addr as u16;
        if let Some(idx) = tags_idx {
            words[idx] = (tags_addr >> 16) as u16;
            words[idx + 1] = tags_addr as u16;
        }
        for idx in ioreq_idxs {
            words[idx] = (ioreq_addr >> 16) as u16;
            words[idx + 1] = ioreq_addr as u16;
        }

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..64 {
            mem.write_u8(ioreq_addr + i, 0);
            mem.write_u8(reply_port_addr + i, 0);
        }
        crate::execlist::init_list_header(&mut mem, reply_port_addr + crate::execlist::MP_MSGLIST);
        mem.write_u8(reply_port_addr + crate::execlist::MP_SIGBIT, 4);
        mem.write_u16(ioreq_addr + IO_COMMAND_OFFSET, TR_ADDREQUEST);
        mem.write_u32(ioreq_addr + crate::execlist::MN_REPLYPORT, reply_port_addr);
        mem.write_u32(ioreq_addr + TR_TIME_SECS_OFFSET, 0);
        mem.write_u32(ioreq_addr + TR_TIME_MICRO_OFFSET, requested_ms * 1000);
        // NP_Entry = the child, TAG_DONE.
        let child_entry = entry + (movea_exec_base_to_a6().len() + child_idx) as u32 * 2;
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);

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
        let parent_task = rt.current_task();
        rt.memory_mut()
            .write_u32(reply_port_addr + crate::execlist::MP_SIGTASK, parent_task);

        let mut wait_io_started = None;
        let mut wait_io_elapsed = None;
        let mut out = Vec::new();
        let code = rt
            .run(
                &mut out,
                Some(&mut |ev: &TraceEvent| match ev.handler_name.as_str() {
                    "AbortIO" | "SendIO" => wait_io_started = Some(std::time::Instant::now()),
                    "WaitIO" => wait_io_elapsed = wait_io_started.map(|t| t.elapsed()),
                    _ => {}
                }),
            )
            .expect("run should succeed");
        (code, rt, ioreq_addr, reply_port_addr, wait_io_elapsed)
    }

    /// Whether `port`'s message list is empty.
    fn port_is_empty(rt: &Runtime<M68kCpu>, port: u32) -> bool {
        let list = port + crate::execlist::MP_MSGLIST;
        rt.memory().read_u32(list + crate::execlist::LH_HEAD) == list + 4
    }

    #[test]
    fn wait_io_on_a_pending_timer_request_waits_and_empties_the_port_issue_295() {
        // codewiz's timersingle: SendIO(0.2 s) + WaitIO must take 0.2 s,
        // and leave the port empty and its signal bit consumed.
        let _guard = lock_host_break();
        let (code, rt, ioreq, port, elapsed) = run_send_io_abort_wait_io(200, false, true, false);
        let elapsed = elapsed.expect("WaitIO should have been dispatched");
        assert_eq!(code, 0, "io_Error of a request that ran its course");
        assert!(
            elapsed >= std::time::Duration::from_millis(190)
                && elapsed < std::time::Duration::from_secs(2),
            "WaitIO must wait out the 200 ms request, not complete it on the spot -- \
             took {elapsed:?}"
        );
        assert!(
            port_is_empty(&rt, port),
            "WaitIO takes the reply off the port"
        );
        let main = rt.current_task();
        assert_eq!(
            rt.memory().read_u32(main + TC_SIGRECVD) & 0x10,
            0,
            "having waited, WaitIO has consumed the port's signal bit"
        );
        assert_eq!(
            rt.memory().read_u8(ioreq + crate::execlist::LN_TYPE),
            crate::execlist::NT_REPLYMSG,
            "the request is a reply, so CheckIO says it is done"
        );
    }

    #[test]
    fn abort_io_replies_the_request_to_its_port_issue_295() {
        // SendIO(2 s) + AbortIO: io_Error is IOERR_ABORTED and the request
        // arrives at the reply port, signalling it, as on real timer.device.
        let _guard = lock_host_break();
        let (_code, rt, ioreq, port, _) = run_send_io_abort_wait_io(2_000, true, false, false);
        assert_eq!(
            rt.memory().read_u8(ioreq + IO_ERROR_OFFSET),
            IOERR_ABORTED as u8
        );
        let list = port + crate::execlist::MP_MSGLIST;
        assert_eq!(
            rt.memory().read_u32(list + crate::execlist::LH_HEAD),
            ioreq,
            "the aborted request is the message on the reply port"
        );
        assert_eq!(
            rt.memory().read_u8(ioreq + crate::execlist::LN_TYPE),
            crate::execlist::NT_REPLYMSG
        );
        let main = rt.current_task();
        assert_ne!(
            rt.memory().read_u32(main + TC_SIGRECVD) & 0x10,
            0,
            "the port's signal bit is set so a Wait loop sees the reply"
        );
    }

    #[test]
    fn wait_io_after_abort_io_returns_at_once_with_ioerr_aborted_issue_295() {
        let _guard = lock_host_break();
        let (code, rt, _ioreq, port, elapsed) = run_send_io_abort_wait_io(2_000, true, true, false);
        assert_eq!(code, i32::from(IOERR_ABORTED), "WaitIO returns io_Error");
        assert!(
            elapsed.expect("WaitIO dispatched") < std::time::Duration::from_millis(1_500),
            "an aborted request must not make WaitIO wait out its 2 s"
        );
        assert!(port_is_empty(&rt, port));
    }

    #[test]
    fn abort_io_from_another_task_wakes_a_task_blocked_in_wait_io_issue_295() {
        // The main task blocks in WaitIO on a 20 s request; a child it
        // started aborts it. The waiter must wake at once with
        // IOERR_ABORTED, not sleep out the 20 s.
        let _guard = lock_host_break();
        let started = std::time::Instant::now();
        let (code, rt, _ioreq, port, _) = run_send_io_abort_wait_io(20_000, false, true, true);
        assert_eq!(code, i32::from(IOERR_ABORTED), "WaitIO returns io_Error");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the aborted request's waiter must not sleep out its 20 s: {:?}",
            started.elapsed()
        );
        assert!(port_is_empty(&rt, port));
    }

    #[test]
    fn open_device_timer_device_succeeds() {
        let _guard = lock_host_break();
        let (code, rt, ioreq_addr) = run_open_timer_device_and_do_io(None);
        assert_eq!(code, 0, "OpenDevice(timer.device) should succeed");
        assert_eq!(
            rt.memory().read_u32(ioreq_addr + IO_DEVICE_OFFSET),
            TIMER_DEVICE_BASE
        );
        assert_eq!(rt.memory().read_u8(ioreq_addr + IO_ERROR_OFFSET), 0);
    }

    #[test]
    fn do_io_get_systime_fills_tv_secs_and_tv_micro() {
        let _guard = lock_host_break();
        let (code, rt, ioreq_addr) = run_open_timer_device_and_do_io(Some((TR_GETSYSTIME, 0, 0)));
        assert_eq!(code, 0);
        let secs = rt.memory().read_u32(ioreq_addr + TR_TIME_SECS_OFFSET);
        let micro = rt.memory().read_u32(ioreq_addr + TR_TIME_MICRO_OFFSET);
        // Any real host clock is well past 8000 days since the Amiga
        // epoch (matching crate::dosdate's own "plausibly recent" test).
        assert!(secs > 8_000 * 86_400, "tv_secs should be large: {secs}");
        assert!(
            micro < 1_000_000,
            "tv_micro should be a sub-second value: {micro}"
        );
    }

    #[test]
    fn do_io_add_request_sleeps_for_the_requested_duration() {
        let _guard = lock_host_break();
        // 40ms -- small enough to keep the suite fast, large enough to
        // reliably distinguish "slept" from "didn't" (same tick count
        // reasoning as crate::dosdate's own Delay test).
        let start = std::time::Instant::now();
        let (code, _rt, _ioreq_addr) =
            run_open_timer_device_and_do_io(Some((TR_ADDREQUEST, 0, 40_000)));
        let elapsed = start.elapsed();
        assert_eq!(code, 0);
        assert!(
            elapsed >= std::time::Duration::from_millis(30),
            "TR_ADDREQUEST should have blocked for roughly 40ms, only blocked {elapsed:?}"
        );
    }

    #[test]
    fn do_io_unknown_command_returns_ioerr_nocmd() {
        let _guard = lock_host_break();
        let (code, rt, ioreq_addr) = run_open_timer_device_and_do_io(Some((999, 0, 0)));
        assert_eq!(code, IOERR_NOCMD as i32);
        assert_eq!(
            rt.memory().read_u8(ioreq_addr + IO_ERROR_OFFSET),
            IOERR_NOCMD as u8
        );
    }

    #[test]
    fn do_io_timer_request_lets_another_ready_task_run() {
        // DoIO(TR_ADDREQUEST) waits for its request the way Delay
        // does (dosdate's delay_lets_another_ready_task_run): a
        // CreateNewProc child spawned right before the parent's 100ms
        // DoIO must get the CPU during it and write its marker. As a
        // flat host sleep it starved every other task: libstdc++'s
        // std::this_thread::sleep_for sleeps through DoIO, so a thread
        // waiting that way for another one hung.
        do_io_timer_request_runs_the_child(0, 100_000);
    }

    #[test]
    fn a_sub_millisecond_do_io_timer_request_lets_another_task_run() {
        // sleep_for(100us): it used to round to a zero wait that never
        // switched. Either the wait or the yield of a request due at
        // once now gives the child its turn; timeval_duration's test
        // pins the resolution.
        do_io_timer_request_runs_the_child(0, 100);
    }

    #[test]
    fn timeval_duration_keeps_the_microseconds() {
        use std::time::Duration;
        for (secs, micro, expected) in [
            (0, 0, Duration::ZERO),
            (0, 100, Duration::from_micros(100)),
            (0, 1_900, Duration::from_micros(1_900)),
            (1, 500_000, Duration::from_millis(1_500)),
        ] {
            assert_eq!(
                timeval_duration(secs, micro),
                expected,
                "{{{secs}, {micro}}}"
            );
        }
    }

    #[test]
    fn timer_wait_follows_the_unit_issue_296() {
        use std::time::Duration;
        let hz = u64::from(ECLOCK_PAL_HZ);
        let wait = |unit, secs, micro| {
            // System time 1000.5 s; E-clock counter 5_000_000_000.
            timer_wait(unit, secs, micro, || (1_000, 500_000), || 5_000_000_000_u64)
        };

        // UNIT_MICROHZ and UNIT_VBLANK: tr_time is the time to wait.
        for unit in [UNIT_MICROHZ, 1] {
            assert_eq!(wait(unit, 0, 250_000), Duration::from_millis(250));
        }
        // UNIT_ECLOCK: an EClockVal of ticks. The reporter's case was
        // freq/4 ticks, a quarter of a second (not 177 ms of microseconds).
        let quarter = wait(UNIT_ECLOCK, 0, (hz / 4) as u32);
        assert!(
            quarter.abs_diff(Duration::from_millis(250)) < Duration::from_micros(2),
            "{quarter:?}"
        );
        // ... and ev_hi counts in units of 2^32 ticks, about 6054 s each.
        let one_hi = wait(UNIT_ECLOCK, 1, 0);
        assert_eq!(one_hi.as_secs(), (1_u64 << 32) / hz);
        // UNIT_WAITUNTIL: the system time to wait for, not a duration.
        assert_eq!(
            wait(UNIT_WAITUNTIL, 1_000, 750_000),
            Duration::from_millis(250)
        );
        assert_eq!(wait(UNIT_WAITUNTIL, 1_001, 0), Duration::from_millis(500));
        // A time that has passed returns at once, down to the microsecond.
        assert_eq!(wait(UNIT_WAITUNTIL, 990, 500_000), Duration::ZERO);
        assert_eq!(wait(UNIT_WAITUNTIL, 1_000, 500_000), Duration::ZERO);
        assert_eq!(wait(UNIT_WAITUNTIL, 1_000, 499_999), Duration::ZERO);
        // UNIT_WAITECLOCK: the counter to wait for, against ReadEClock's.
        let ahead = wait(
            UNIT_WAITECLOCK,
            1,
            (5_000_000_000_u64 - (1_u64 << 32) + hz / 4) as u32,
        );
        assert!(
            ahead.abs_diff(Duration::from_millis(250)) < Duration::from_micros(2),
            "{ahead:?}"
        );
        assert_eq!(
            wait(
                UNIT_WAITECLOCK,
                1,
                (5_000_000_000_u64 - (1_u64 << 32) - 1) as u32
            ),
            Duration::ZERO,
            "one tick in the past"
        );
        assert_eq!(wait(UNIT_WAITECLOCK, 0, 0), Duration::ZERO);
    }

    #[test]
    fn open_device_records_the_timer_unit_in_io_unit_issue_296() {
        let _guard = lock_host_break();
        for unit in 0..=4_u16 {
            let (_code, rt, ioreq_addr) = run_open_timer_unit_and_do_io(unit, None);
            assert_eq!(
                timer_unit_of(rt.memory(), ioreq_addr),
                u32::from(unit),
                "a request copied from the opened one must still name unit {unit}"
            );
            assert_ne!(
                rt.memory().read_u32(ioreq_addr + IO_UNIT_OFFSET),
                0,
                "io_Unit is non-NULL for every unit, as on a real machine"
            );
        }
    }

    #[test]
    fn open_device_with_a_unit_above_4_acts_as_microhz_issue_296() {
        let _guard = lock_host_break();
        let (_code, rt, ioreq_addr) = run_open_timer_unit_and_do_io(9, None);
        assert_eq!(timer_unit_of(rt.memory(), ioreq_addr), UNIT_MICROHZ);
        assert_eq!(
            rt.memory().read_u32(ioreq_addr + IO_UNIT_OFFSET),
            timer_unit_token(UNIT_MICROHZ),
            "io_Unit is overwritten, not left holding an earlier open's unit"
        );
    }

    #[test]
    fn do_io_wait_until_a_past_time_returns_at_once_issue_296() {
        // Before the fix a UNIT_WAITUNTIL request for system time {10, 0}
        // (1978) was a ten-second wait; with the real semantics it is
        // already due. The bound is far above any slow CI runner's start-up.
        let _guard = lock_host_break();
        let started = std::time::Instant::now();
        let (code, _rt, _ioreq) = run_open_timer_unit_and_do_io(3, Some((TR_ADDREQUEST, 10, 0)));
        let elapsed = started.elapsed();
        assert_eq!(code, 0);
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "a past UNIT_WAITUNTIL time must come back at once, took {elapsed:?}"
        );
    }

    #[test]
    fn a_zero_do_io_timer_request_yields_to_another_ready_task() {
        // {0, 0}, used as a yield: due at once, it still gives the
        // ready child a turn before the parent goes on.
        do_io_timer_request_runs_the_child(0, 0);
    }

    /// The parent creates a child that writes a marker, then calls
    /// `DoIO(TR_ADDREQUEST)` for `secs`/`micro` and returns the marker:
    /// the child must have run by the time `DoIO` returns.
    fn do_io_timer_request_runs_the_child(secs: u32, micro: u32) {
        const NP_ENTRY: u32 = 0x8000_0000 + 1000 + 3; // TAG_USER + NP_Dummy + NP_Entry

        fn patch(words: &mut [u16], idx: usize, value: u32) {
            words[idx] = (value >> 16) as u16;
            words[idx + 1] = value as u16;
        }

        let entry = TRAP_TABLE_END;
        let mut words = Vec::new();

        // --- parent: CreateNewProc(tags); DoIO(ioreq); return marker ---
        words.extend_from_slice(&movea_dos_base_to_a6());
        words.push(0x223C); // move.l #imm32,D1 = tags (patched below)
        let tags_idx = words.len();
        words.extend_from_slice(&[0, 0]);
        words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc
        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched below)
        let ioreq_idx = words.len();
        words.extend_from_slice(&[0, 0]);
        words.extend_from_slice(&jsr_disp16_a6(-456)); // DoIO
        words.push(move_imm_to_a(0)); // A0 = marker (patched below)
        let marker_idx = words.len();
        words.extend_from_slice(&[0, 0]);
        words.push(move_a_indirect_to_d0(0)); // D0 = *marker
        words.push(RTS); // -> EXIT_STUB_ADDR, exit code = the marker

        // --- child: write the marker and exit ---
        let child_entry = entry + (words.len() as u32) * 2;
        words.push(move_imm_to_a(0)); // A0 = marker (patched below)
        let marker_idx_child = words.len();
        words.extend_from_slice(&[0, 0]);
        words.push(0x7000 | 0x2A); // moveq #0x2A,d0
        words.push(move_d0_to_a_indirect(0)); // *marker = D0
        words.push(RTS); // -> TASK_EXIT_STUB_ADDR, pre-pushed by CreateNewProc

        let code_end = entry + (words.len() as u32) * 2;
        let marker_addr = code_end + 16;
        let tags_addr = marker_addr + 16;
        let ioreq_addr = tags_addr + 32;
        let load_end = ioreq_addr + 64;
        patch(&mut words, tags_idx, tags_addr);
        patch(&mut words, ioreq_idx, ioreq_addr);
        patch(&mut words, marker_idx, marker_addr);
        patch(&mut words, marker_idx_child, marker_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker_addr, 0);
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        mem.write_u32(tags_addr + 8, 0);
        mem.write_u32(tags_addr + 12, 0);
        for i in 0..40 {
            mem.write_u8(ioreq_addr + i, 0);
        }
        mem.write_u32(ioreq_addr + IO_DEVICE_OFFSET, TIMER_DEVICE_BASE);
        mem.write_u16(ioreq_addr + IO_COMMAND_OFFSET, TR_ADDREQUEST);
        mem.write_u32(ioreq_addr + TR_TIME_SECS_OFFSET, secs);
        mem.write_u32(ioreq_addr + TR_TIME_MICRO_OFFSET, micro);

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
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x2A,
            "the child must have run and written the marker during the parent's \
             DoIO({secs}s, {micro}us), not been starved of the CPU"
        );
        assert_eq!(rt.memory().read_u8(ioreq_addr + IO_ERROR_OFFSET), 0);
    }

    #[test]
    fn run_io_request_unit_level_get_systime() {
        let mut mem = FlatMemory::new(0x1000);
        let ioreq = 0x100u32;
        mem.write_u32(ioreq + IO_DEVICE_OFFSET, TIMER_DEVICE_BASE);
        mem.write_u16(ioreq + IO_COMMAND_OFFSET, TR_GETSYSTIME);
        assert_eq!(run_io_request(&mut mem, ioreq), 0);
        assert!(mem.read_u32(ioreq + TR_TIME_SECS_OFFSET) > 8_000 * 86_400);
    }

    #[test]
    fn send_io_wait_io_check_io_abort_io_via_dispatch() {
        // SendIO(ioreq) [TR_GETSYSTIME] then WaitIO(ioreq) -> D0 =
        // io_Error (0); separately CheckIO/AbortIO never block or fail
        // since every request here already completed synchronously.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = name (patched)
        let name_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7000); // moveq #0,d0
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched)
        let ioreq_idx1 = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice
        words.push(move_imm_to_a(1)); // A1 = ioreq again (patched)
        let ioreq_idx2 = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-462)); // SendIO
        words.push(move_imm_to_a(1)); // A1 = ioreq again (patched)
        let ioreq_idx3 = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-468)); // CheckIO -> D0 = ioreq
        words.push(0x2600); // move.l d0,d3 (stash CheckIO's result)
        words.push(move_imm_to_a(1)); // A1 = ioreq again (patched)
        let ioreq_idx4 = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-480)); // AbortIO (no-op)
        words.push(move_imm_to_a(1)); // A1 = ioreq again (patched)
        let ioreq_idx5 = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-474)); // WaitIO -> D0 = io_Error
        words.push(RTS);

        let name_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        for idx in [ioreq_idx1, ioreq_idx2, ioreq_idx3, ioreq_idx4, ioreq_idx5] {
            words[idx] = (ioreq_addr >> 16) as u16;
            words[idx + 1] = ioreq_addr as u16;
        }
        words[name_idx] = (name_addr >> 16) as u16;
        words[name_idx + 1] = name_addr as u16;

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..40 {
            mem.write_u8(ioreq_addr + i, 0);
        }
        mem.write_u16(ioreq_addr + IO_COMMAND_OFFSET, TR_GETSYSTIME);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: ioreq_addr + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "WaitIO should report io_Error == 0");
    }

    // --- timer.device's library-style vectors (TimerBase idiom) ---

    #[test]
    fn timer_base_idiom_fetches_io_device_and_calls_sub_time() {
        // The full RKRM-documented sequence, byte-for-byte the shape
        // that crashed with the old sentinel io_Device: OpenDevice,
        // then `movea.l (0x14,a0),a6` (A6 = io_Device = "TimerBase"),
        // then `jsr -48(a6)` (SubTime) -- exactly what the real PhxAss
        // assembler executes for its stats line. Uses a borrow-needing
        // input pair so the micro-underflow path is covered too:
        // (10s, 200000us) - (3s, 500000us) = (6s, 700000us).
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let name = b"timer.device\0";

        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = name (patched)
        let name_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7000); // moveq #0,d0 (unit)
        words.push(move_imm_to_a(1)); // A1 = ioreq (patched)
        let ioreq_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x7200); // moveq #0,d1 (flags)
        words.extend_from_slice(&jsr_disp16_a6(-444)); // OpenDevice
        words.push(move_imm_to_a(0)); // A0 = ioreq again (patched)
        let ioreq_idx2 = words.len();
        words.push(0);
        words.push(0);
        words.push(0x2C68); // movea.l (0x14,a0),a6 -- A6 = io_Device
        words.push(0x0014);
        words.push(move_imm_to_a(0)); // A0 = dest timeval (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src timeval (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x4EAE); // jsr -48(a6) -- SubTime
        words.push(0xFFD0);
        words.push(0x4EAE); // jsr -54(a6) -- CmpTime(dest, src): dest is
        words.push(0xFFCA); // now later than src, so D0 = -1
        words.push(RTS);

        let name_addr = entry + (movea_exec_base_to_a6().len() + words.len()) as u32 * 2;
        let ioreq_addr = (name_addr + name.len() as u32 + 3) & !3;
        let dest_addr = ioreq_addr + 64;
        let src_addr = dest_addr + 8;
        for (idx, value) in [
            (name_idx, name_addr),
            (ioreq_idx, ioreq_addr),
            (ioreq_idx2, ioreq_addr),
            (dest_idx, dest_addr),
            (src_idx, src_addr),
        ] {
            words[idx] = (value >> 16) as u16;
            words[idx + 1] = value as u16;
        }

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        for i in 0..40 {
            mem.write_u8(ioreq_addr + i, 0);
        }
        mem.write_u32(dest_addr, 10);
        mem.write_u32(dest_addr + 4, 200_000);
        mem.write_u32(src_addr, 3);
        mem.write_u32(src_addr + 4, 500_000);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "CmpTime(later, earlier) should return -1");
        assert_eq!(rt.memory().read_u32(dest_addr), 6, "SubTime tv_secs");
        assert_eq!(
            rt.memory().read_u32(dest_addr + 4),
            700_000,
            "SubTime tv_micro (borrow path)"
        );
    }

    /// `CheckIO` of dos.library's `dl_TimeReq` reports it done, as a
    /// request fresh from `OpenDevice` is: it starts marked replied, not
    /// zeroed, or a guest polling `CheckIO` before reusing it would spin
    /// forever (issue #461).
    #[test]
    fn check_io_of_dl_timereq_reports_it_done_461() {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        let mut words = movea_dos_base_to_a6().to_vec();
        words.push(0x226E); // movea.l (58,a6),a1 -- A1 = dl_TimeReq
        words.push(0x003A);
        words.extend_from_slice(&movea_exec_base_to_a6());
        words.push(0x4EAE); // jsr -468(a6) -- CheckIO
        words.push((-468i16) as u16);
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + (words.len() as u32) * 2,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let timereq = rt
            .memory()
            .read_u32(crate::dispatch::DOS_LIBRARY_BASE + crate::dispatch::DOS_DL_TIMEREQ_OFFSET);
        assert_ne!(timereq, 0);
        assert_eq!(code as u32, timereq, "CheckIO returns the request: done");
    }

    #[test]
    fn dl_timereq_idiom_fetches_io_device_and_calls_read_eclock() {
        // libnix's clock() (clock.o in libnix20.a) bypasses
        // OpenDevice/DoIO entirely: it reads
        // ((struct DosLibrary*)DOSBase)->dl_TimeReq->io_Device directly
        // and calls through it at LVO -60 (ReadEClock). Before
        // dl_TimeReq was populated this read back the sentinel prefill
        // left at DOS_LIBRARY_BASE's unmodeled positive offsets, so the
        // call jumped through a bogus address and crashed -- see
        // dispatch::DOS_DL_TIMEREQ_OFFSET's doc.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = movea_dos_base_to_a6().to_vec(); // A6 = DOS_LIBRARY_BASE
        words.push(0x206E); // movea.l (58,a6),a0 -- A0 = dl_TimeReq
        words.push(0x003A);
        words.push(0x2C68); // movea.l (0x14,a0),a6 -- A6 = io_Device
        words.push(0x0014);
        words.push(move_imm_to_a(0)); // A0 = dest eclock (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(0x4EAE); // jsr -60(a6) -- ReadEClock
        words.push(0xFFC4);
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 16;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: dest_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, ECLOCK_PAL_HZ as i32,
            "ReadEClock's D0 return (eclock ticks/sec)"
        );
        assert_ne!(
            rt.memory().read_u32(dest_addr),
            0,
            "or the eclock high word"
        );
    }

    #[test]
    fn add_time_carries_micro_overflow_into_seconds() {
        // AddTime via its real LVO with A6 pointed straight at
        // TIMER_DEVICE_BASE (skipping OpenDevice -- the vector table is
        // populated unconditionally at Runtime::new time):
        // (1s, 600000us) + (2s, 700000us) = (4s, 300000us).
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = dest (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // AddTime
        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 4;
        let src_addr = dest_addr + 8;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;
        words[src_idx] = (src_addr >> 16) as u16;
        words[src_idx + 1] = src_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(dest_addr, 1);
        mem.write_u32(dest_addr + 4, 600_000);
        mem.write_u32(src_addr, 2);
        mem.write_u32(src_addr + 4, 700_000);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
        assert_eq!(rt.memory().read_u32(dest_addr), 4, "AddTime tv_secs");
        assert_eq!(
            rt.memory().read_u32(dest_addr + 4),
            300_000,
            "AddTime tv_micro (carry path)"
        );
    }

    #[test]
    fn add_time_normal_microseconds_carry() {
        // (0s, 800_000µs) + (0s, 700_000µs) = (1s, 500_000µs). Normal carry
        // path with valid microseconds (< 1_000_000 each).
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = dest (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // AddTime
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 4;
        let src_addr = dest_addr + 8;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;
        words[src_idx] = (src_addr >> 16) as u16;
        words[src_idx + 1] = src_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(dest_addr, 0);
        mem.write_u32(dest_addr + 4, 800_000);
        mem.write_u32(src_addr, 0);
        mem.write_u32(src_addr + 4, 700_000);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.memory().read_u32(dest_addr), 1, "AddTime tv_secs");
        assert_eq!(
            rt.memory().read_u32(dest_addr + 4),
            500_000,
            "AddTime tv_micro"
        );
    }

    #[test]
    fn sub_time_borrow_wraps_seconds() {
        // (0s, 0µs) - (1s, 0µs) = (-1s, 0µs) = (u32::MAX, 0). Tests that
        // the borrow loop handles secs_diff = -1 correctly and wrapping.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = dest (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-48)); // SubTime
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 4;
        let src_addr = dest_addr + 8;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;
        words[src_idx] = (src_addr >> 16) as u16;
        words[src_idx + 1] = src_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(dest_addr, 0);
        mem.write_u32(dest_addr + 4, 0);
        mem.write_u32(src_addr, 1);
        mem.write_u32(src_addr + 4, 0);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            rt.memory().read_u32(dest_addr),
            u32::MAX,
            "SubTime tv_secs (wraps)"
        );
        assert_eq!(rt.memory().read_u32(dest_addr + 4), 0, "SubTime tv_micro");
    }

    #[test]
    fn sub_time_normal_borrow() {
        // (1s, 0µs) - (0s, 100_000µs) = (0s, 900_000µs). Normal single
        // borrow path — verifies the loop works for the common case.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = dest (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-48)); // SubTime
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 4;
        let src_addr = dest_addr + 8;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;
        words[src_idx] = (src_addr >> 16) as u16;
        words[src_idx + 1] = src_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(dest_addr, 1);
        mem.write_u32(dest_addr + 4, 0);
        mem.write_u32(src_addr, 0);
        mem.write_u32(src_addr + 4, 100_000);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.memory().read_u32(dest_addr), 0, "SubTime tv_secs");
        assert_eq!(
            rt.memory().read_u32(dest_addr + 4),
            900_000,
            "SubTime tv_micro"
        );
    }

    #[test]
    fn add_time_out_of_spec_micros() {
        // (0s, 2_000_000µs) + (3s, 0us) = (5s, 0us).
        // Micro > 1_000_000 is out of spec (must be normalized per
        // timer.device docs) but the fix handles it correctly.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = dest (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // AddTime
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 4;
        let src_addr = dest_addr + 8;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;
        words[src_idx] = (src_addr >> 16) as u16;
        words[src_idx + 1] = src_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(dest_addr, 0);
        mem.write_u32(dest_addr + 4, 2_000_000);
        mem.write_u32(src_addr, 3);
        mem.write_u32(src_addr + 4, 0);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.memory().read_u32(dest_addr), 5, "AddTime tv_secs");
        assert_eq!(rt.memory().read_u32(dest_addr + 4), 0, "AddTime tv_micro");
    }

    #[test]
    fn sub_time_out_of_spec_micros() {
        // (4s, 0µs) - (0s, 2_000_000µs) = (2s, 0µs).
        // Micro > 1_000_000 is out of spec but handled correctly.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = dest (patched)
        let dest_idx = words.len();
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1)); // A1 = src (patched)
        let src_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-48)); // SubTime
        words.push(RTS);

        let dest_addr = entry + (words.len() as u32) * 2 + 4;
        let src_addr = dest_addr + 8;
        words[dest_idx] = (dest_addr >> 16) as u16;
        words[dest_idx + 1] = dest_addr as u16;
        words[src_idx] = (src_addr >> 16) as u16;
        words[src_idx + 1] = src_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(dest_addr, 4);
        mem.write_u32(dest_addr + 4, 0);
        mem.write_u32(src_addr, 0);
        mem.write_u32(src_addr + 4, 2_000_000);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: src_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.memory().read_u32(dest_addr), 2, "SubTime tv_secs");
        assert_eq!(rt.memory().read_u32(dest_addr + 4), 0, "SubTime tv_micro");
    }

    #[test]
    fn get_sys_time_and_read_eclock_vectors_report_plausible_values() {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = timeval dest (patched)
        let tv_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-66)); // GetSysTime
        words.push(move_imm_to_a(0)); // A0 = EClockVal dest (patched)
        let ev_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-60)); // ReadEClock -> D0 = rate
        words.push(RTS);

        let tv_addr = entry + (words.len() as u32) * 2 + 4;
        let ev_addr = tv_addr + 8;
        words[tv_idx] = (tv_addr >> 16) as u16;
        words[tv_idx + 1] = tv_addr as u16;
        words[ev_idx] = (ev_addr >> 16) as u16;
        words[ev_idx + 1] = ev_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: ev_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, ECLOCK_PAL_HZ,
            "ReadEClock should return the PAL E-Clock rate in D0"
        );
        // Same "plausibly recent" bound as the TR_GETSYSTIME test.
        assert!(rt.memory().read_u32(tv_addr) > 8_000 * 86_400);
        // The E-Clock tick count for any recent time exceeds 32 bits
        // (8000 days * 86400 * 709379 >> 2^32), so ev_hi must be
        // non-zero -- catches an accidental 32-bit truncation.
        assert!(
            rt.memory().read_u32(ev_addr) > 0,
            "ev_hi should be non-zero"
        );
    }

    /// The host clock behind `GetSysTime` and `ReadEClock` must resolve
    /// microseconds, not DateStamp's 1/50s ticks: with the latter, every
    /// `tv_micro` was a multiple of 20000 and every interval timed with
    /// `ReadEClock` a multiple of 20 ms.
    #[test]
    fn host_time_has_microsecond_resolution() {
        let off_tick = (0..1000).any(|_| !host_time_secs_micro().1.is_multiple_of(20_000));
        assert!(off_tick, "every sample fell on a 1/50s boundary");
    }

    // --- ReadEClock under --clock-mhz (issue #102) ---

    #[test]
    fn read_eclock_reports_the_pal_rate_in_d0_even_under_clock_mhz_mode() {
        // The single most load-bearing detail of the whole --clock-mhz
        // feature: the *rate* ReadEClock reports in D0 must stay
        // ECLOCK_PAL_HZ regardless of the configured clock -- see
        // read_eclock_handler's doc comment for why (real hardware
        // derives the E-Clock from the chipset's video/CIA timing, not
        // the CPU's own clock, so a faster/slower emulated CPU has no
        // business changing the reported rate, only the numerator).
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = EClockVal dest (patched)
        let ev_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-60)); // ReadEClock -> D0 = rate
        words.push(RTS);

        let ev_addr = entry + (words.len() as u32) * 2 + 4;
        words[ev_idx] = (ev_addr >> 16) as u16;
        words[ev_idx + 1] = ev_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);

        let mut cpu = M68kCpu::new();
        cpu.set_clock_mhz(Some(7.14)); // an arbitrary, non-round rate
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: ev_addr + 8,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, ECLOCK_PAL_HZ,
            "ReadEClock's D0 rate must stay ECLOCK_PAL_HZ regardless of --clock-mhz"
        );
    }

    #[test]
    fn read_eclock_under_clock_mhz_mode_derives_ticks_from_emulated_cycles_not_wall_clock() {
        // Two ReadEClock calls, bracketing a handful of ordinary guest
        // instructions, at a deliberately very slow configured clock
        // (100 Hz -- `set_clock_mhz`'s `mhz` argument is in MHz, so
        // 0.0001). At that rate even the tiny number of real 68000
        // cycles a few NOPs and their surrounding MOVEA/JSR setup cost
        // (tens of cycles) works out to hundreds of milliseconds of
        // *emulated* elapsed time -- hundreds of thousands of E-Clock
        // ticks. A host wall clock, by contrast, cannot produce
        // anywhere near that many ticks for a handful of synchronous
        // instructions inside a single host function call (a few
        // microseconds at most, worth low single-digit ticks at
        // ECLOCK_PAL_HZ's ~0.71 ticks/microsecond). So a large observed
        // delta here can only come from the cycle-derived formula, not
        // from `host_time_secs_micro`, which is exactly what this test
        // pins down: read_eclock_handler must actually be branching on
        // `Cpu::clock_hz` rather than falling through to the host-clock
        // path by accident.
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;

        let mut words = Vec::new();
        words.push(move_imm_to_a(6)); // A6 = TIMER_DEVICE_BASE
        words.push((TIMER_DEVICE_BASE >> 16) as u16);
        words.push(TIMER_DEVICE_BASE as u16);
        words.push(move_imm_to_a(0)); // A0 = ev1 dest (patched)
        let ev1_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-60)); // ReadEClock #1
        words.push(0x4E71); // NOP
        words.push(0x4E71); // NOP
        words.push(0x4E71); // NOP -- "guest instructions between them"
        words.push(move_imm_to_a(0)); // A0 = ev2 dest (patched)
        let ev2_idx = words.len();
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-60)); // ReadEClock #2
        words.push(RTS);

        let ev1_addr = entry + (words.len() as u32) * 2 + 4;
        let ev2_addr = ev1_addr + 8;
        words[ev1_idx] = (ev1_addr >> 16) as u16;
        words[ev1_idx + 1] = ev1_addr as u16;
        words[ev2_idx] = (ev2_addr >> 16) as u16;
        words[ev2_idx + 1] = ev2_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);

        let mut cpu = M68kCpu::new();
        cpu.set_clock_mhz(Some(0.0001)); // 100 Hz
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: ev2_addr + 8,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, ECLOCK_PAL_HZ,
            "ReadEClock's D0 rate must stay ECLOCK_PAL_HZ under --clock-mhz too"
        );

        let ev1 = (u64::from(rt.memory().read_u32(ev1_addr)) << 32)
            | u64::from(rt.memory().read_u32(ev1_addr + 4));
        let ev2 = (u64::from(rt.memory().read_u32(ev2_addr)) << 32)
            | u64::from(rt.memory().read_u32(ev2_addr + 4));
        assert!(
            ev2 > ev1,
            "the second ReadEClock should report a later tick count than the first"
        );
        let delta = ev2 - ev1;
        assert!(
            delta > 50_000,
            "a handful of guest instructions at 100 Hz should be hundreds of thousands of \
             E-Clock ticks apart if the delta is cycle-derived, not wall-clock-derived; got \
             {delta}"
        );
    }

    // --- CloseDevice ---

    #[test]
    fn close_device_after_a_failed_open_is_a_harmless_no_op() {
        let _guard = lock_host_break();
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = 0 (never-opened ioreq)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-450)); // CloseDevice
        words.push(0x7000 | 0x2A); // moveq #42,d0
        words.push(RTS);

        let mut rt = exec_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 42);
    }

    // Per-process DOS state (issue #326). Each case runs a parent and a
    // `CreateNewProc` child that interleave through `Wait`/`Signal`, and
    // reports what the *parent* sees afterwards as the exit code.

    /// `move.l #imm,dN` as three words.
    fn imm_to_d(n: u16, value: u32) -> [u16; 3] {
        [move_imm_to_d(n), (value >> 16) as u16, value as u16]
    }

    /// `SetIoErr(code)` with `A6` = dos.library.
    fn set_io_err_words(code: u32) -> Vec<u16> {
        let mut w = imm_to_d(1, code).to_vec();
        w.extend_from_slice(&jsr_disp16_a6(-462));
        w
    }

    /// `move.l d0,(addr).l`.
    fn store_d0_at(addr: u32) -> [u16; 3] {
        [0x23C0, (addr >> 16) as u16, addr as u16]
    }

    /// `move.l (addr).l,d0`.
    fn load_d0_from(addr: u32) -> [u16; 3] {
        [0x2039, (addr >> 16) as u16, addr as u16]
    }

    /// What a [`run_case`] program needs besides its code.
    #[derive(Default)]
    struct ProcCase {
        /// Installed before the run, so `Lock`/`CurrentDir` work.
        vfs: Option<crate::vfs::Vfs>,
        /// NUL-terminated strings, at [`str_addr`]`(marker, offset)`.
        strings: Vec<(u32, &'static [u8])>,
        /// Adds this tag to the child's `CreateNewProc` with its value
        /// read from [`extra_tag_cell`] -- the parent's `before_spawn`
        /// code stores a lock there.
        extra_tag: Option<u32>,
        /// More tags, with values known before the run.
        tags: Vec<(u32, TagValue)>,
        /// The main program's name, its `cli_CommandName`.
        program_name: &'static str,
        /// The main program's command path (Amiga paths, on `vfs`).
        command_dirs: Vec<&'static str>,
        /// Asserts the guest heap has as much free space after the run as
        /// before it: what the children allocated, they freed.
        heap_must_come_back: bool,
        /// Asserts what the program wrote to its output.
        expected_output: Option<&'static [u8]>,
    }

    /// The value of a [`ProcCase::tags`] tag.
    enum TagValue {
        Plain(u32),
        /// The address of the case's string at this offset.
        Str(u32),
    }

    /// Where a case's string at `offset` lives.
    fn str_addr(marker: u32, offset: u32) -> u32 {
        marker + 0x100 + offset
    }

    /// The extra tag's value cell for a given shared word.
    fn extra_tag_cell(marker: u32) -> u32 {
        marker + 16 + 12
    }

    /// `Lock(str_addr(marker, offset), ACCESS_READ)`; `A6` = dos.library.
    fn lock_words(marker: u32, offset: u32) -> Vec<u16> {
        let mut w = imm_to_d(1, str_addr(marker, offset)).to_vec();
        w.extend_from_slice(&imm_to_d(2, 0xFFFF_FFFE)); // ACCESS_READ
        w.extend_from_slice(&jsr_disp16_a6(-84));
        w
    }

    /// `CurrentDir(D0)` (the lock a `Lock` just returned).
    fn current_dir_of_d0_words() -> Vec<u16> {
        let mut w = vec![0x2200]; // move.l d0,d1
        w.extend_from_slice(&jsr_disp16_a6(-126));
        w
    }

    /// Removes a test's directory when dropped, even if the test panics.
    struct TempRoot(std::path::PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A `SYS:` volume over a fresh directory holding `a/fa` and `b/fb`,
    /// and a guard that removes the directory afterwards.
    fn vfs_with_two_dirs() -> (crate::vfs::Vfs, TempRoot) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "volamos-procstate-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["a", "b"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("a/fa"), b"x").unwrap();
        std::fs::write(root.join("b/fb"), b"x").unwrap();
        let vfs = crate::vfs::Vfs::new(crate::vfs::VfsConfig {
            volumes: vec![("SYS".to_string(), root.clone())],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        (vfs, TempRoot(root))
    }

    /// Runs `before_spawn` in the parent, then spawns a child running
    /// `child_body`, then the parent waits for the child to finish and
    /// runs `after_wait`. The program's exit code is the parent's `D0`
    /// when `after_wait` ends. `A6` is dos.library at the start of each
    /// of the three pieces. `child_body` and `after_wait` are given the
    /// address of a shared word (`store_d0_at`/`load_d0_from`) the child
    /// can use to report to the parent.
    fn run_parent_and_child(
        before_spawn: &[u16],
        child_body: &dyn Fn(u32) -> Vec<u16>,
        after_wait: &dyn Fn(u32) -> Vec<u16>,
    ) -> i32 {
        run_case(
            ProcCase::default(),
            &|_| before_spawn.to_vec(),
            child_body,
            after_wait,
        )
    }

    /// [`run_parent_and_child`] with a [`ProcCase`]; `before_spawn` also
    /// gets the shared word's address.
    fn run_case(
        case: ProcCase,
        before_spawn: &dyn Fn(u32) -> Vec<u16>,
        child_body: &dyn Fn(u32) -> Vec<u16>,
        after_wait: &dyn Fn(u32) -> Vec<u16>,
    ) -> i32 {
        let _guard = lock_host_break();
        let entry = TRAP_TABLE_END;
        // The shared word and the tag list sit after the code; the code's
        // size doesn't depend on those addresses (every immediate is a
        // full 32 bits), so build once to measure and again for real.
        let build = |marker: u32, tags_addr: u32| {
            let mut words = Vec::new();
            words.extend_from_slice(&movea_dos_base_to_a6());
            words.extend_from_slice(&before_spawn(marker));
            words.extend_from_slice(&movea_dos_base_to_a6());
            words.extend_from_slice(&imm_to_d(1, tags_addr));
            words.extend_from_slice(&jsr_disp16_a6(-498)); // CreateNewProc
            words.extend_from_slice(&movea_exec_base_to_a6());
            words.extend_from_slice(&imm_to_d(0, 0x0001_0000));
            words.extend_from_slice(&jsr_disp16_a6(-318)); // Wait
            words.extend_from_slice(&movea_dos_base_to_a6());
            words.extend_from_slice(&after_wait(marker));
            words.push(RTS);

            let child_entry = entry + (words.len() as u32) * 2;
            words.extend_from_slice(&movea_dos_base_to_a6());
            words.extend_from_slice(&child_body(marker));
            words.extend_from_slice(&movea_exec_base_to_a6());
            let parent_imm_idx = words.len();
            words.push(move_imm_to_a(1)); // A1 = parent task (patched below)
            words.extend_from_slice(&[0, 0]);
            words.extend_from_slice(&imm_to_d(0, 0x0001_0000));
            words.extend_from_slice(&jsr_disp16_a6(-324)); // Signal
            words.push(RTS); // -> the task-exit stub
            (words, child_entry, parent_imm_idx)
        };
        let (measured, ..) = build(0, 0);
        let marker = entry + (measured.len() as u32) * 2 + 16;
        let tags_addr = marker + 16;
        let (words, child_entry, parent_imm_idx) = build(marker, tags_addr);
        let load_end = marker + 0x400;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &words);
        mem.write_u32(marker, 0);
        mem.write_u32(tags_addr, NP_ENTRY);
        mem.write_u32(tags_addr + 4, child_entry);
        let mut next_tag = tags_addr + 8;
        if let Some(tag) = case.extra_tag {
            mem.write_u32(next_tag, tag);
            mem.write_u32(next_tag + 4, 0); // filled in by the parent's code
            next_tag += 8;
        }
        for (tag, value) in &case.tags {
            mem.write_u32(next_tag, *tag);
            mem.write_u32(
                next_tag + 4,
                match value {
                    TagValue::Plain(v) => *v,
                    TagValue::Str(offset) => str_addr(marker, *offset),
                },
            );
            next_tag += 8;
        }
        mem.write_u32(next_tag, 0);
        mem.write_u32(next_tag + 4, 0);
        for (offset, text) in &case.strings {
            let mut at = str_addr(marker, *offset);
            for &b in *text {
                mem.write_u8(at, b);
                at += 1;
            }
            mem.write_u8(at, 0);
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                program_name: case.program_name.to_string(),
                ..StartConfig::default()
            },
        );
        if let Some(vfs) = case.vfs {
            rt.set_vfs(vfs);
        }
        if !case.command_dirs.is_empty() {
            let dirs: Vec<String> = case.command_dirs.iter().map(|d| d.to_string()).collect();
            assert!(
                rt.set_command_dirs(&dirs).is_empty(),
                "the command path locks"
            );
        }
        let parent_task = rt.current_task();
        rt.memory_mut()
            .write_u32(entry + (parent_imm_idx as u32) * 2 + 2, parent_task);
        let free_before = rt.heap_mut().free_bytes();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        if let Some(expected) = case.expected_output {
            assert_eq!(out, expected, "what the program wrote");
        }
        if case.heap_must_come_back {
            assert_eq!(
                free_before,
                rt.heap_mut().free_bytes(),
                "the children's heap blocks were not all freed"
            );
        }
        code
    }

    #[test]
    fn a_childs_failed_call_does_not_change_the_parents_io_err_326() {
        // Real `IoErr()` is `pr_Result2` of the calling process. The
        // child's `SetIoErr(222)` must not show up in the parent's.
        let code = run_parent_and_child(
            &set_io_err_words(111),
            &|_| set_io_err_words(222),
            &|_| jsr_disp16_a6(-132).to_vec(), // IoErr
        );
        assert_eq!(code, 111, "the parent's IoErr belongs to the parent");
    }

    #[test]
    fn a_child_starts_with_a_clean_io_err_and_keeps_its_own_326() {
        // The child starts at 0, not its parent's 111, and sets its own
        // value; the parent reads back what the child saw first.
        let child_first = |marker: u32| {
            let mut w = jsr_disp16_a6(-132).to_vec(); // IoErr
            w.extend_from_slice(&store_d0_at(marker));
            w.extend_from_slice(&set_io_err_words(222));
            w
        };
        let code = run_parent_and_child(&set_io_err_words(111), &child_first, &|marker| {
            load_d0_from(marker).to_vec()
        });
        assert_eq!(code, 0, "a new process doesn't inherit its parent's IoErr");
    }

    /// `move.l d0,d7`.
    const MOVE_D0_TO_D7: u16 = 0x2E00;
    /// `sub.l d7,d0`.
    const SUB_D7_FROM_D0: u16 = 0x9087;

    #[test]
    fn a_childs_select_output_does_not_redirect_the_parents_output_326() {
        // The parent remembers its Output(); the child SelectOutput()s some
        // other handle; the parent's Output() must be unchanged. The exit
        // code is the difference, 0 when it is.
        let mut before = jsr_disp16_a6(-60).to_vec(); // Output
        before.push(MOVE_D0_TO_D7);
        let child = |_| {
            let mut w = imm_to_d(1, 0x1234).to_vec();
            w.extend_from_slice(&jsr_disp16_a6(-300)); // SelectOutput
            w
        };
        let after = |_| {
            let mut w = jsr_disp16_a6(-60).to_vec(); // Output
            w.push(SUB_D7_FROM_D0);
            w
        };
        let code = run_parent_and_child(&before, &child, &after);
        assert_eq!(code, 0, "the parent's Output() changed to the child's");
    }

    #[test]
    fn a_childs_select_input_does_not_redirect_the_parents_input_326() {
        let mut before = jsr_disp16_a6(-54).to_vec(); // Input
        before.push(MOVE_D0_TO_D7);
        let child = |_| {
            let mut w = imm_to_d(1, 0x1234).to_vec();
            w.extend_from_slice(&jsr_disp16_a6(-294)); // SelectInput
            w
        };
        let after = |_| {
            let mut w = jsr_disp16_a6(-54).to_vec(); // Input
            w.push(SUB_D7_FROM_D0);
            w
        };
        let code = run_parent_and_child(&before, &child, &after);
        assert_eq!(code, 0, "the parent's Input() changed to the child's");
    }

    #[test]
    fn a_childs_select_output_swaps_its_own_pr_cos_326() {
        // Select twice: the second call returns what the first selected,
        // and Output() then reports the latest -- all on the child's own
        // pr_COS.
        let child = |marker: u32| {
            let mut w = imm_to_d(1, 0x1234).to_vec();
            w.extend_from_slice(&jsr_disp16_a6(-300)); // SelectOutput
            w.extend_from_slice(&imm_to_d(1, 0x5678));
            w.extend_from_slice(&jsr_disp16_a6(-300)); // returns 0x1234
            w.extend_from_slice(&store_d0_at(marker));
            w
        };
        let code = run_parent_and_child(&[], &child, &|marker| load_d0_from(marker).to_vec());
        assert_eq!(code, 0x1234);
    }

    #[test]
    fn a_childs_current_dir_does_not_move_the_parents_326() {
        // Parent: CurrentDir(Lock("a")). Child: CurrentDir(Lock("b")).
        // Back in the parent, the relative name "fa" (only in a/) must
        // still resolve: the exit code is that Lock's result.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(0, b"a"), (8, b"b"), (16, b"fa")],
            extra_tag: None,
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 0);
                w.extend_from_slice(&current_dir_of_d0_words());
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 8);
                w.extend_from_slice(&current_dir_of_d0_words());
                w
            },
            &|marker| lock_words(marker, 16),
        );
        assert_ne!(
            code, 0,
            "the parent's relative Lock(\"fa\") failed: its cwd moved"
        );
    }

    #[test]
    fn a_child_starts_in_its_parents_current_dir_326() {
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(0, b"a"), (16, b"fa")],
            extra_tag: None,
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 0);
                w.extend_from_slice(&current_dir_of_d0_words());
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 16);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_ne!(code, 0, "the child didn't start in its parent's directory");
    }

    /// `Cli()` with `A6` = dos.library: `D0` and `A0` = the address of the
    /// child's `struct CommandLineInterface` (`Cli()` converts `pr_CLI`,
    /// which is a BPTR, itself), or `0` with no CLI.
    fn cli_address_words() -> Vec<u16> {
        vec![
            0x4EAE,
            (-492i16) as u16, // jsr Cli(a6)
            0x2040,           // movea.l d0,a0
        ]
    }

    /// After [`cli_address_words`]: `D0` = the length and first character
    /// of the `BSTR` the CLI field at `offset` points at, as `len << 8 |
    /// char`.
    fn cli_bstr_head_words(offset: u16) -> Vec<u16> {
        let mut w = cli_address_words();
        w.extend_from_slice(&[
            0x2028, offset, // move.l offset(a0),d0
            0xE588, // lsl.l #2,d0
            0x2040, // movea.l d0,a0
            0x7000, // moveq #0,d0
            0x1010, // move.b (a0),d0
            0xE148, // lsl.w #8,d0
            0x1028, 0x0001, // move.b 1(a0),d0
        ]);
        w
    }

    /// A case that gives the child a CLI, with `tags` besides, and has it
    /// report `D0` after `child_words` through the shared word.
    fn np_cli_case(tags: Vec<(u32, TagValue)>) -> ProcCase {
        let mut all = vec![(NP_CLI, TagValue::Plain(1))];
        all.extend(tags);
        ProcCase {
            tags: all,
            ..Default::default()
        }
    }

    #[test]
    fn a_child_whose_pr_cos_is_a_copy_of_the_parents_output_writes_it_571() {
        // What libnix's posix_spawn() does for its child (`copy()` and
        // `run()` in sources/nix20/extra/posix_spawn.c): a new FileHandle
        // with the parent's fh_Port, fh_Type and fh_Arg1, set as pr_COS,
        // and a program then writes with PutStr. It wrote nowhere.
        let case = ProcCase {
            strings: vec![(0, b"posix\n")],
            expected_output: Some(b"posix\n"),
            ..Default::default()
        };
        let code = run_case(
            case,
            // The parent's Output(), for the child to copy.
            &|marker| {
                let mut w = jsr_disp16_a6(-60).to_vec();
                w.extend_from_slice(&store_d0_at(marker + 8));
                w
            },
            &|marker| {
                let mut w = imm_to_d(1, 0).to_vec(); // DOS_FILEHANDLE
                w.extend_from_slice(&imm_to_d(2, 0));
                w.extend_from_slice(&jsr_disp16_a6(-228)); // AllocDosObject
                w.push(0x2A00); // move.l d0,d5: the copy
                w.extend_from_slice(&load_d0_from(marker + 8)); // the parent's BPTR
                w.extend_from_slice(&[
                    0xE588, // lsl.l #2,d0
                    0x2040, // movea.l d0,a0
                    0x2245, // movea.l d5,a1
                    0x2368, 8, 8, // fh_Type
                    0x2368, 4, 4, // fh_Port
                    0x2368, 36, 36,     // fh_Arg1
                    0x2805, // move.l d5,d4
                    0xE48C, // lsr.l #2,d4: the copy's BPTR
                ]);
                // pr_COS of this process
                w.extend_from_slice(&movea_exec_base_to_a6());
                w.extend_from_slice(&[0x93C9]); // suba.l a1,a1
                w.extend_from_slice(&jsr_disp16_a6(-294)); // FindTask(NULL)
                w.extend_from_slice(&[0x2040, 0x2144, PR_COS_OFFSET as u16]); // movea.l d0,a0; move.l d4,pr_COS(a0)
                w.extend_from_slice(&movea_dos_base_to_a6());
                w.extend_from_slice(&imm_to_d(1, str_addr(marker, 0)));
                w.extend_from_slice(&jsr_disp16_a6(-948)); // PutStr
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0, "PutStr in the child succeeded");
    }

    #[test]
    fn a_task_that_is_not_a_process_has_no_cli_to_read_568() {
        // A `Task` from AddTask is 92 bytes; `pr_CLI` is at offset 172 of a
        // `Process`, so whatever lies there is not a BPTR.
        let mut mem = FlatMemory::new(0x1000);
        let task = 0x100;
        mem.write_u8(task + LN_TYPE, NT_TASK);
        mem.write_u32(task + PR_CLI_OFFSET, 0x40);
        assert_eq!(process_cli(&mem, task), 0);
        assert_eq!(caller_command_name(&mem, task), "");
        mem.write_u8(task + LN_TYPE, NT_PROCESS);
        assert_eq!(
            process_cli(&mem, task),
            0x100,
            "a Process: the BPTR, as an address"
        );
    }

    #[test]
    fn np_cli_gives_the_child_a_cli_568() {
        // posix_spawn() from libnix reads pr_CLI in its child and runs the
        // program with RunCommand() only if it is set: a child without
        // one returned 127 and ran nothing.
        let child = |marker: u32| {
            let mut w = vec![0x4EAE, (-492i16) as u16]; // Cli()
            w.extend_from_slice(&store_d0_at(marker));
            w
        };
        let load = |marker: u32| load_d0_from(marker).to_vec();
        let with = run_case(np_cli_case(vec![]), &|_| vec![], &child, &load);
        assert_ne!(with, 0, "NP_Cli: Cli() is the child's own CLI");
        let without = run_case(ProcCase::default(), &|_| vec![], &child, &load);
        assert_eq!(without, 0, "no NP_Cli: no CLI, as before");
    }

    #[test]
    fn np_commandname_names_the_childs_cli_568() {
        let case = np_cli_case(vec![(NP_COMMANDNAME, TagValue::Str(0))]);
        let case = ProcCase {
            strings: vec![(0, b"ab")],
            ..case
        };
        let code = run_case(
            case,
            &|_| vec![],
            &|marker| {
                let mut w = cli_bstr_head_words(16); // cli_CommandName
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0x0261, "length 2, then 'a'");
    }

    #[test]
    fn np_cli_command_name_defaults_to_the_callers_568() {
        let case = ProcCase {
            program_name: "xyz",
            ..np_cli_case(vec![])
        };
        let code = run_case(
            case,
            &|_| vec![],
            &|marker| {
                let mut w = cli_bstr_head_words(16);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0x0378, "length 3, then 'x'");
    }

    #[test]
    fn np_cli_default_stack_is_the_childs_stack_in_longwords_568() {
        // cli_DefaultStack is what posix_spawn()'s child overwrites, and
        // what a command run from it gets as its own default.
        let case = np_cli_case(vec![(NP_STACKSIZE, TagValue::Plain(0x2000))]);
        let code = run_case(
            case,
            &|_| vec![],
            &|marker| {
                let mut w = cli_address_words();
                w.extend_from_slice(&[0x2028, 52]); // move.l cli_DefaultStack(a0),d0
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0x2000 / 4);
    }

    #[test]
    fn np_cli_child_gets_a_cli_module_fail_level_and_buffers_568() {
        // cli_Module (60) starts clear for posix_spawn() to save and set;
        // the fail level and background flag are what AllocDosObject
        // (DOS_CLI) gives; the prompt and current directory name are
        // there to write to.
        let child = |marker: u32| {
            let mut w = cli_address_words();
            w.extend_from_slice(&[0x2028, 60]); // cli_Module
            w.extend_from_slice(&store_d0_at(marker));
            w.extend_from_slice(&cli_address_words());
            w.extend_from_slice(&[0x2028, 20]); // cli_FailLevel
            w.extend_from_slice(&store_d0_at(marker + 4));
            w.extend_from_slice(&cli_address_words());
            w.extend_from_slice(&[0x2028, 24]); // cli_Prompt
            w.extend_from_slice(&store_d0_at(marker + 8));
            w.extend_from_slice(&cli_address_words());
            w.extend_from_slice(&[0x2028, 4]); // cli_SetName
            w.extend_from_slice(&store_d0_at(marker + 12));
            w
        };
        // Exit code: module 0 and fail level 10, with a prompt and a
        // directory name buffer: 1 when all hold.
        let check = |marker: u32| {
            let mut w = imm_to_d(7, 1).to_vec();
            w.extend_from_slice(&load_d0_from(marker));
            w.extend_from_slice(&[0x4A80, 0x6702, 0x7E00]); // tst.l d0; beq.s +2; moveq #0,d7
            w.extend_from_slice(&load_d0_from(marker + 4));
            w.extend_from_slice(&[0x0480, 0, 10]); // subi.l #10,d0
            w.extend_from_slice(&[0x6702, 0x7E00]); // beq.s +2; moveq #0,d7
            w.extend_from_slice(&load_d0_from(marker + 8));
            w.extend_from_slice(&[0x4A80, 0x6602, 0x7E00]); // tst.l d0; bne.s +2; moveq #0,d7
            w.extend_from_slice(&load_d0_from(marker + 12));
            w.extend_from_slice(&[0x4A80, 0x6602, 0x7E00]);
            w.push(0x2007); // move.l d7,d0
            w
        };
        let code = run_case(np_cli_case(vec![]), &|_| vec![], &child, &check);
        assert_eq!(code, 1);
    }

    #[test]
    fn np_cli_child_starts_with_the_callers_prompt_568() {
        // AROS createnewproc.c copies the prompt too. The child reads
        // it with GetPrompt() into a buffer after the case's strings.
        let case = ProcCase {
            strings: vec![(0, b"hi> ")],
            ..np_cli_case(vec![])
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = imm_to_d(1, str_addr(marker, 0)).to_vec();
                w.extend_from_slice(&jsr_disp16_a6(-582)); // SetPrompt
                w
            },
            &|marker| {
                let buffer = str_addr(marker, 0x40);
                let mut w = imm_to_d(1, buffer).to_vec();
                w.extend_from_slice(&imm_to_d(2, 16));
                w.extend_from_slice(&jsr_disp16_a6(-588)); // GetPrompt
                w.push(0x7000); // moveq #0,d0
                w.extend_from_slice(&[0x3039, (buffer >> 16) as u16, buffer as u16]); // move.w (buffer).l,d0
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0x6869, "\"hi\"");
    }

    /// After [`cli_address_words`]: `D0` = how many nodes `cli_CommandDir`
    /// chains.
    fn command_dir_count_words() -> Vec<u16> {
        let mut w = cli_address_words();
        w.extend_from_slice(&[
            0x2028, 8,      // move.l cli_CommandDir(a0),d0
            0x7200, // moveq #0,d1
            0x4A80, // loop: tst.l d0
            0x670A, // beq.s done
            0x5281, // addq.l #1,d1
            0xE588, // lsl.l #2,d0
            0x2040, // movea.l d0,a0
            0x2010, // move.l (a0),d0
            0x60F2, // bra.s loop
            0x2001, // done: move.l d1,d0
        ]);
        w
    }

    #[test]
    fn np_cli_copies_the_callers_command_path_by_default_568() {
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            command_dirs: vec!["SYS:a", "SYS:b"],
            ..np_cli_case(vec![])
        };
        let code = run_case(
            case,
            &|_| vec![],
            &|marker| {
                let mut w = command_dir_count_words();
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 2, "a node for each of SYS:a and SYS:b");
    }

    #[test]
    fn np_cli_without_a_caller_path_has_none_568() {
        let code = run_case(
            np_cli_case(vec![]),
            &|_| vec![],
            &|marker| {
                let mut w = command_dir_count_words();
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn an_explicit_np_path_of_null_is_no_command_path_568() {
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            command_dirs: vec!["SYS:a", "SYS:b"],
            ..np_cli_case(vec![(NP_PATH, TagValue::Plain(0))])
        };
        let code = run_case(
            case,
            &|_| vec![],
            &|marker| {
                let mut w = command_dir_count_words();
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0, "the caller's path is only the default");
    }

    #[test]
    fn np_path_is_the_childs_command_path_as_given_568() {
        // A one-node list in the parent's data: the child's cli_CommandDir
        // is that BPTR, not a copy of it, and the process ends cleanly
        // with it.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            command_dirs: vec!["SYS:a", "SYS:b"],
            extra_tag: Some(NP_PATH),
            ..np_cli_case(vec![])
        };
        let node = |marker: u32| (marker + 0x80) >> 2;
        let code = run_case(
            case,
            &|marker| {
                let mut w = imm_to_d(0, node(marker)).to_vec();
                w.extend_from_slice(&store_d0_at(extra_tag_cell(marker)));
                w
            },
            &|marker| {
                let mut w = cli_address_words();
                w.extend_from_slice(&[0x2028, 8]); // cli_CommandDir
                w.extend_from_slice(&store_d0_at(marker + 4));
                w
            },
            &|marker| {
                let mut w = load_d0_from(marker + 4).to_vec();
                w.extend_from_slice(&[0x0480, (node(marker) >> 16) as u16, node(marker) as u16]); // subi.l #node,d0
                w
            },
        );
        assert_eq!(code, 0, "the child's list is the one NP_Path named");
    }

    #[test]
    fn np_cli_children_free_their_cli_when_they_end_568() {
        // The CLI, its four buffers, its command path and the locks on it
        // all go back to the heap, whatever the children did with them.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(0, b"p")],
            command_dirs: vec!["SYS:a", "SYS:b"],
            heap_must_come_back: true,
            ..np_cli_case(vec![])
        };
        let code = run_case(
            case,
            &|_| vec![],
            &|marker| {
                // SetPrompt and SetCurrentDirName on the child's own CLI.
                let mut w = imm_to_d(1, str_addr(marker, 0)).to_vec();
                w.extend_from_slice(&jsr_disp16_a6(-582));
                w
            },
            &|_| vec![0x7000], // moveq #0,d0
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn np_current_dir_sets_the_childs_current_dir_326() {
        // The parent stays in SYS:, locks "b" into the NP_CurrentDir tag;
        // the child finds "fb" (only in b/) relative to it, and the
        // parent still can't.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(8, b"b"), (24, b"fb")],
            extra_tag: Some(NP_CURRENTDIR),
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 8);
                w.extend_from_slice(&store_d0_at(extra_tag_cell(marker)));
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 24);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| {
                // exit = child's Lock("fb") result, but 0 if the parent
                // can resolve "fb" too (it must not).
                let mut w = lock_words(marker, 24);
                w.push(0x2E00); // move.l d0,d7 = parent's own result
                w.extend_from_slice(&load_d0_from(marker));
                w.push(0x4A87); // tst.l d7
                w.push(0x6702); // beq.s +2 (parent failed: keep d0)
                w.push(0x7000); // moveq #0,d0
                w
            },
        );
        assert_ne!(code, 0, "NP_CurrentDir wasn't the child's directory");
    }

    /// `SetProgramDir(D0)` (the lock a `Lock` just returned).
    fn set_program_dir_of_d0_words() -> Vec<u16> {
        let mut w = vec![0x2200]; // move.l d0,d1
        w.extend_from_slice(&jsr_disp16_a6(-594));
        w
    }

    #[test]
    fn a_childs_set_program_dir_does_not_move_the_parents_progdir_326() {
        // Parent: SetProgramDir(Lock("a")). Child: SetProgramDir(Lock("b")).
        // Back in the parent PROGDIR:fa (only in a/) must still resolve.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(0, b"a"), (8, b"b"), (16, b"PROGDIR:fa")],
            extra_tag: None,
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 0);
                w.extend_from_slice(&set_program_dir_of_d0_words());
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 8);
                w.extend_from_slice(&set_program_dir_of_d0_words());
                w
            },
            &|marker| lock_words(marker, 16),
        );
        assert_ne!(code, 0, "the parent's PROGDIR: moved to the child's");
    }

    #[test]
    fn a_child_inherits_its_parents_progdir_326() {
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(0, b"a"), (16, b"PROGDIR:fa")],
            extra_tag: None,
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 0);
                w.extend_from_slice(&set_program_dir_of_d0_words());
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 16);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_ne!(code, 0, "the child couldn't resolve its parent's PROGDIR:");
    }

    #[test]
    fn np_home_dir_sets_the_childs_progdir_326() {
        // The parent has no PROGDIR:; the child gets "b" through NP_HomeDir
        // and finds fb there; the parent still can't resolve PROGDIR:fb.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(8, b"b"), (24, b"PROGDIR:fb")],
            extra_tag: Some(NP_HOMEDIR),
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 8);
                w.extend_from_slice(&store_d0_at(extra_tag_cell(marker)));
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 24);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 24);
                w.push(0x2E00); // move.l d0,d7 = the parent's own result
                w.extend_from_slice(&load_d0_from(marker));
                w.push(0x4A87); // tst.l d7
                w.push(0x6702); // beq.s +2 (parent failed: keep d0)
                w.push(0x7000); // moveq #0,d0
                w
            },
        );
        assert_ne!(code, 0, "NP_HomeDir wasn't the child's PROGDIR:");
    }

    #[test]
    fn an_explicit_np_current_dir_of_zero_is_no_current_directory_326() {
        // The tag is present with value 0 (the cell is never filled in):
        // the child doesn't get a DupLock of its parent's "a", so it
        // can't see "fa" relative to it.
        let (vfs, _root) = vfs_with_two_dirs();
        let case = ProcCase {
            vfs: Some(vfs),
            strings: vec![(0, b"a"), (16, b"fa")],
            extra_tag: Some(NP_CURRENTDIR),
            ..Default::default()
        };
        let code = run_case(
            case,
            &|marker| {
                let mut w = lock_words(marker, 0);
                w.extend_from_slice(&current_dir_of_d0_words());
                w
            },
            &|marker| {
                let mut w = lock_words(marker, 16);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0, "NP_CurrentDir 0 still inherited the parent's");
    }

    /// `SetVar(name, value, -1, GVF_LOCAL_ONLY)`; strings at the offsets.
    fn set_local_var_words(marker: u32, name: u32, value: u32) -> Vec<u16> {
        let mut w = imm_to_d(1, str_addr(marker, name)).to_vec();
        w.extend_from_slice(&imm_to_d(2, str_addr(marker, value)));
        w.extend_from_slice(&imm_to_d(3, 0xFFFF_FFFF));
        w.extend_from_slice(&imm_to_d(4, 0x0200)); // GVF_LOCAL_ONLY
        w.extend_from_slice(&jsr_disp16_a6(-900));
        w
    }

    /// `GetVar(name, buffer, 32, GVF_LOCAL_ONLY)`, then `D0` = the
    /// buffer's first byte (0 if the call failed and left it untouched).
    fn first_byte_of_local_var_words(marker: u32, name: u32, buffer: u32) -> Vec<u16> {
        let mut w = imm_to_d(1, str_addr(marker, name)).to_vec();
        w.extend_from_slice(&imm_to_d(2, str_addr(marker, buffer)));
        w.extend_from_slice(&imm_to_d(3, 32));
        w.extend_from_slice(&imm_to_d(4, 0x0200)); // GVF_LOCAL_ONLY
        w.extend_from_slice(&jsr_disp16_a6(-906));
        w.push(0x7000); // moveq #0,d0
        let at = str_addr(marker, buffer);
        w.extend_from_slice(&[0x1039, (at >> 16) as u16, at as u16]); // move.b (at).l,d0
        w
    }

    #[test]
    fn a_childs_local_var_does_not_change_the_parents_326() {
        // Parent: V=parent. Child: V=child. The parent must still read
        // "parent" ('p' = 0x70), not "child" ('c' = 0x63).
        let case = ProcCase {
            strings: vec![(0, b"V"), (8, b"parent"), (16, b"child")],
            ..ProcCase::default()
        };
        let code = run_case(
            case,
            &|marker| set_local_var_words(marker, 0, 8),
            &|marker| set_local_var_words(marker, 0, 16),
            &|marker| first_byte_of_local_var_words(marker, 0, 64),
        );
        assert_eq!(code, i32::from(b'p'), "the parent's variable changed");
    }

    #[test]
    fn a_child_starts_with_a_copy_of_its_parents_local_vars_326() {
        let case = ProcCase {
            strings: vec![(0, b"V"), (8, b"parent")],
            ..ProcCase::default()
        };
        let code = run_case(
            case,
            &|marker| set_local_var_words(marker, 0, 8),
            &|marker| {
                let mut w = first_byte_of_local_var_words(marker, 0, 64);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, i32::from(b'p'), "NP_CopyVars defaults to TRUE");
    }

    #[test]
    fn a_childs_copied_local_vars_are_in_its_pr_local_vars() {
        // The child reads the name of the first node of its own
        // pr_LocalVars, as libnix's startup walks the list for environ.
        let case = ProcCase {
            strings: vec![(0, b"V"), (8, b"parent")],
            ..ProcCase::default()
        };
        let code = run_case(
            case,
            &|marker| set_local_var_words(marker, 0, 8),
            &|marker| {
                let mut w = vec![
                    0x2078, 0x0004, // movea.l 4.w,a0 (ExecBase)
                    0x2068, 0x0114, // movea.l 276(a0),a0 (ThisTask)
                    0x2068, 0x00D0, // movea.l 208(a0),a0 (pr_LocalVars.mlh_Head)
                    0x2068, 0x000A, // movea.l 10(a0),a0 (ln_Name)
                    0x7000, // moveq #0,d0
                    0x1010, // move.b (a0),d0
                ];
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, i32::from(b'V'), "no node for the copied variable");
    }

    #[test]
    fn np_copy_vars_false_gives_the_child_no_local_vars_326() {
        // The tag's cell is never filled in, so its value is 0 (FALSE).
        let case = ProcCase {
            strings: vec![(0, b"V"), (8, b"parent")],
            extra_tag: Some(NP_COPYVARS),
            ..ProcCase::default()
        };
        let code = run_case(
            case,
            &|marker| set_local_var_words(marker, 0, 8),
            &|marker| {
                let mut w = first_byte_of_local_var_words(marker, 0, 64);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 0, "the child saw its parent's variable");
    }

    /// `SetFileSysTask(D0)` with `A6` = dos.library.
    fn set_file_sys_task_words(value: u32) -> Vec<u16> {
        let mut w = imm_to_d(1, value).to_vec();
        w.extend_from_slice(&jsr_disp16_a6(-528));
        w
    }

    #[test]
    fn a_childs_set_file_sys_task_does_not_change_the_parents_326() {
        let code = run_parent_and_child(
            &set_file_sys_task_words(7),
            &|_| set_file_sys_task_words(99),
            &|_| jsr_disp16_a6(-522).to_vec(), // GetFileSysTask
        );
        assert_eq!(code, 7, "pr_FileSystemTask belongs to the process");
    }

    #[test]
    fn a_child_starts_with_its_parents_file_system_task_326() {
        let code = run_parent_and_child(
            &set_file_sys_task_words(7),
            &|marker| {
                let mut w = jsr_disp16_a6(-522).to_vec();
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 7, "CreateNewProc copies pr_FileSystemTask");
    }

    /// `AllocTrap(n)`, switching `A6` to exec.library first.
    fn alloc_trap_words(n: u32) -> Vec<u16> {
        let mut w = movea_exec_base_to_a6().to_vec();
        w.extend_from_slice(&imm_to_d(0, n));
        w.extend_from_slice(&jsr_disp16_a6(-342));
        w
    }

    #[test]
    fn a_childs_traps_are_its_own() {
        // The parent's AllocTrap(-1) takes TRAP #14; the child's still
        // gets TRAP #14, from its own tc_TrapAlloc.
        let code = run_parent_and_child(
            &alloc_trap_words(0xFFFF_FFFF),
            &|marker| {
                let mut w = alloc_trap_words(0xFFFF_FFFF);
                w.extend_from_slice(&store_d0_at(marker));
                w
            },
            &|marker| load_d0_from(marker).to_vec(),
        );
        assert_eq!(code, 14, "the child's mask is not the parent's");
    }
}
