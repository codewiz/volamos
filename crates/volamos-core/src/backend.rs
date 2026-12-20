//! The [`m68k`] crate backend: a concrete [`Cpu`] implementation.
//!
//! `volamos` doesn't implement its own m68k interpreter; this module wires
//! the third-party [`m68k`](https://docs.rs/m68k) crate's `CpuCore` behind
//! the [`Cpu`] trait defined in [`crate::cpu`].
//!
//! # Choice of backend
//!
//! The `m68k` crate (not to be confused with any similarly-named crate) is
//! a safe, embeddable M68000-family interpreter with:
//!
//! - an [`AddressBus`] trait for host-provided memory/devices, matching
//!   the shape of our own [`AddressSpace`] closely enough that
//!   [`FlatMemory`] can implement both;
//! - a `CpuCore::step` that surfaces A-line traps, F-line traps, `TRAP
//!   #n`, `BKPT #n`, and illegal instructions as distinct
//!   [`m68k::StepResult`] variants *without* taking the corresponding
//!   hardware exception, which is exactly the hook AmigaOS library-call
//!   dispatch (traditionally implemented via A-line opcodes in a jump
//!   table) needs.
//!
//! # Trait fit
//!
//! [`crate::cpu::Cpu::Memory`] is a single associated type, so the guest
//! memory implementation needs to satisfy both our [`AddressSpace`] trait
//! and `m68k`'s [`AddressBus`] trait. Rather than introduce a wrapper
//! type, [`AddressBus`] is implemented directly for [`FlatMemory`] in this
//! module (in terms of the [`AddressSpace`] methods it already has), so
//! `M68kCpu::Memory = FlatMemory`.
//!
//! No changes were needed to the `Cpu` trait's method signatures; only
//! `StopReason` gained a payload (see [`crate::cpu::TrapInfo`]) so callers
//! can tell which trap fired and where.

use m68k::{AddressBus, CpuCore, StepResult};

use crate::cpu::{AddressRegister, Cpu, DataRegister, StopReason, TrapInfo, TrapKind};
use crate::m68kops::{self, ControlFlowOp};
use crate::memory::{AddressSpace, FlatMemory, MisalignedCost, StoreSize};

/// Re-exported so callers (the CLI's `--cpu` flag) can name a model
/// without depending on the `m68k` crate directly -- see
/// [`M68kCpu::with_config`].
pub use m68k::CpuType;

/// Start of the low guest-memory region reserved for a fake AmigaOS
/// library jump table.
///
/// A later stage populates this region with trap-triggering entries (one
/// A-line opcode per library vector, conventionally at negative offsets
/// from a library base pointer) so that guest `JSR`/`JMP` instructions
/// through a library base land here and surface as [`StopReason::Trap`].
/// Guest code and data must be loaded above [`TRAP_TABLE_END`].
///
/// The region starts at `0x400`, not 0: `0x000..0x400` is the 68000
/// exception vector table (256 vectors of 4 bytes) and belongs to the
/// guest, which may install handlers in any of them -- `AbsExecBase` at
/// address 4 is the one cell of it the runtime fills in, as on a real
/// Amiga (issue #414).
pub const TRAP_TABLE_BASE: u32 = 0x0400;

/// Size in bytes of the reserved trap table region.
///
/// 6 KiB is far more than any single classic AmigaOS library's jump
/// table needs (even `exec.library`'s is under 1 KiB), leaving headroom
/// for several libraries' worth of fake vectors before guest code/data
/// must start -- plus, above [`crate::dispatch::EXEC_LIBRARY_BASE`],
/// enough positive-offset room for a real (if partial) `struct ExecBase`
/// including its `LibList` at the real NDK-documented offset (378), see
/// [`crate::dispatch::EXEC_BASE_LIBLIST_OFFSET`]'s docs. Grown from the
/// original `0x1000` specifically to fit that, then again from `0x1200`
/// to fit three more real library bases (the standard Workbench math
/// libraries -- see `crate::mathlibs`'s module docs) each needing their
/// own negative-offset jump table plus positive-offset `struct Library`
/// header room, then once more from `0x1800` for `timer.device`'s real
/// device base (see `crate::dispatch::TIMER_DEVICE_BASE`), then once
/// more from `0x1A00` for `mathffp.library`'s real base (see
/// `crate::dispatch::MATHFFP_LIBRARY_BASE`), then once more from
/// `0x1C00` for `locale.library`'s real base (see
/// `crate::dispatch::LOCALE_LIBRARY_BASE`), then once more (this time
/// a *double*-size, `0x400` chunk -- see
/// `crate::dispatch::INTUITION_LIBRARY_BASE`'s doc for why) from
/// `0x1E00` for `intuition.library`’s real base, then once more from
/// `0x2200` for `bsdsocket.library`’s real base (see
/// `crate::dispatch::BSDSOCKET_LIBRARY_BASE`), then once more from
/// `0x2400` for `graphics.library`’s real base (see
/// `crate::dispatch::GRAPHICS_LIBRARY_BASE`), then once more (this time
/// two `0x200` chunks at once) from `0x2600` for
/// `mathieeesingbas.library`/`mathieeesingtrans.library`'s real bases
/// (see `crate::dispatch::MATHIEEESINGBAS_LIBRARY_BASE`/
/// `MATHIEEESINGTRANS_LIBRARY_BASE`) -- same reasoning each time, then
/// once more from `0x2A00` for `SetFunction`'s stub pool (see
/// `crate::execsetfunc::STUB_POOL_BASE`) -- not a library base at all,
/// just scratch space for synthesized "old function" stubs -- then once
/// more (this time just 4 bytes -- one `ILLEGAL` opcode word plus one
/// padding word, rounded up to keep [`TRAP_TABLE_END`] 4-byte aligned,
/// which the heap-start rounding in `crate::dispatch::Runtime::new`'s
/// own doc relies on -- no library involved at all) from `0x2C00` for
/// [`crate::dispatch::DEFAULT_TRAP_CODE_ADDR`] (issue #167's
/// second half): first a stub put straight into FPU exception vectors'
/// slots, so the `m68k` crate's internal exception delivery (which
/// bypasses [`Cpu::take_hardware_exception`] entirely) landed on a clean
/// trap instead of falling through the then-zeroed exception-vector-table
/// span into [`crate::dispatch::CONTINUATION_STUB_ADDR`] by accident, and
/// now exec's default trap code, `ExecBase.TaskTrapCode`, which every
/// vector's trap entry stub leads to (see
/// `crate::dispatch::TRAP_ENTRY_STUBS_ADDR`) -- and
/// finally once more from `0x2C04` for `battclock.resource`'s real base
/// (see `crate::dispatch::BATTCLOCK_RESOURCE_BASE`), a `0x200` chunk
/// like the library bases before it, which pushes those two
/// end-anchored stubs (both defined relative to [`TRAP_TABLE_END`]) up
/// with it, and once more from `0x2E04` for `expansion.library`'s real
/// base (see `crate::dispatch::EXPANSION_LIBRARY_BASE`) -- whose
/// `struct ExpansionBase` is the largest header this runtime builds, so
/// its base sits lower in its chunk than the others' do -- and once more
/// from `0x3004` for `icon.library`'s real base (see
/// `crate::dispatch::ICON_LIBRARY_BASE`), and once more from `0x3204`
/// for `console.device`'s (see `crate::dispatch::CONSOLE_DEVICE_BASE`),
/// and once more from `0x3404` for `keymap.library`'s (see
/// `crate::dispatch::KEYMAP_LIBRARY_BASE`), and once more from `0x3604`
/// for `scsi.device`'s (see `crate::dispatch::SCSI_DEVICE_BASE`; a double
/// chunk, as its base carries the `NSCMD_DEVICEQUERY` command list), and
/// once more from `0x3A04` for `bsdsocket.library`'s, whose resolver calls
/// outgrew its first chunk (see `crate::dispatch::BSDSOCKET_LIBRARY_BASE`),
/// and once more from `0x4204` for the `volamos.audio` AHI driver's (see
/// `crate::dispatch::AHISUB_LIBRARY_BASE`).
pub const TRAP_TABLE_SIZE: u32 = 0x4004;

/// First guest address *after* the reserved trap table region
/// (exclusive). Guest code, data, and stack should live at or above this
/// address.
pub const TRAP_TABLE_END: u32 = TRAP_TABLE_BASE + TRAP_TABLE_SIZE;

impl AddressBus for FlatMemory {
    fn read_byte(&mut self, address: u32) -> u8 {
        self.count_read(address, 1);
        AddressSpace::read_u8(self, address)
    }

    fn read_word(&mut self, address: u32) -> u16 {
        self.count_read(address, 2);
        AddressSpace::read_u16(self, address)
    }

    fn read_long(&mut self, address: u32) -> u32 {
        self.count_read(address, 4);
        AddressSpace::read_u32(self, address)
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        self.count_write(address, 1);
        if self.intercept_store(address, u32::from(value), StoreSize::Byte) {
            return;
        }
        self.check_guest_store(address, 1);
        AddressSpace::write_u8(self, address, value);
    }

    fn write_word(&mut self, address: u32, value: u16) {
        self.count_write(address, 2);
        if self.intercept_store(address, u32::from(value), StoreSize::Word) {
            return;
        }
        self.check_guest_store(address, 2);
        AddressSpace::write_u16(self, address, value);
    }

    fn write_long(&mut self, address: u32, value: u32) {
        self.count_write(address, 4);
        if self.intercept_store(address, value, StoreSize::Long) {
            return;
        }
        self.check_guest_store(address, 4);
        AddressSpace::write_u32(self, address, value);
    }

    /// The `m68k` crate calls this once per exception dispatch, in
    /// `jump_vector`, immediately before it reads the vector -- and
    /// nowhere else (m68k 0.17.0). `--sanitize`'s low-memory check uses
    /// it to tell that read from a guest data access; see
    /// [`crate::sanitize::ShadowMap::note_vector_fetch`].
    fn ipl_release_sample(&mut self) {
        self.note_vector_fetch();
    }

    /// Instruction-stream word read -- distinct from [`Self::
    /// read_word`] so `--cache`'s modeled instruction cache (issue
    /// #148, [`crate::memory::FlatMemory::enable_icache`]) only ever
    /// sees real opcode/extension-word fetches, never ordinary data
    /// reads. The access still counts toward `--clock-mhz`'s
    /// access-count reporting exactly as it would have under the
    /// default (which delegates to `read_word`), via
    /// `count_read_untimed` -- "untimed" because `--mem-wait`'s
    /// latency model bills data accesses only; see
    /// `FlatMemory::enable_mem_timing`'s doc for why fetch misses are
    /// left uncharged for now.
    fn read_immediate_word(&mut self, address: u32) -> u16 {
        self.count_read_untimed();
        self.icache_note_instruction_fetch(address, 2);
        AddressSpace::read_u16(self, address)
    }

    /// As [`Self::read_immediate_word`], for a long instruction-stream
    /// read (a 4-byte immediate operand).
    fn read_immediate_long(&mut self, address: u32) -> u32 {
        self.count_read_untimed();
        self.icache_note_instruction_fetch(address, 4);
        AddressSpace::read_u32(self, address)
    }

    /// See [`m68k::AddressBus::last_fetch_was_cached`]'s doc; backed by
    /// [`FlatMemory::icache_last_fetch_was_cached`].
    fn last_fetch_was_cached(&self) -> bool {
        self.icache_last_fetch_was_cached()
    }

    /// See [`m68k::AddressBus::begin_instruction_fetches`]'s doc;
    /// backed by [`FlatMemory::icache_begin_instruction_fetches`].
    fn begin_instruction_fetches(&mut self) {
        self.icache_begin_instruction_fetches();
    }

    /// See [`m68k::AddressBus::instruction_fetches_were_cached`]'s
    /// doc; backed by [`FlatMemory::icache_fetches_were_cached`].
    fn instruction_fetches_were_cached(&self) -> bool {
        self.icache_fetches_were_cached()
    }

    /// See [`m68k::AddressBus::instruction_fetch_stall_cycles`]'s doc;
    /// backed by [`FlatMemory::fetch_stall_cycles`]. `0` unless
    /// [`FlatMemory::enable_fetch_stall`] installed a fill cost.
    fn instruction_fetch_stall_cycles(&self) -> u32 {
        self.fetch_stall_cycles()
    }

    /// The whole guest address space is one plain, side-effect-free
    /// `Vec<u8>` (see [`FlatMemory`]'s doc comment) -- exactly what the
    /// `jit` feature's [`m68k::CpuCore::run_batch`] fast path needs, and
    /// harmless to expose unconditionally since `step`/`execute` never
    /// call this hook regardless of feature flags (see
    /// [`m68k::AddressBus::fast_mem`]'s doc comment).
    ///
    /// **Except** when a sanitizer shadow map is installed
    /// ([`FlatMemory::shadow`] is `Some`, see the CLI's `--sanitize`
    /// flag and `crate::sanitize`'s module doc): this returns `None` in
    /// that case, unconditionally, and this is the single most
    /// important correctness detail in the whole sanitizer feature.
    /// `fast_mem` hands the `m68k` crate a raw pointer straight into the
    /// backing `Vec<u8>`; `run_batch`'s trace-JIT fast path reads and
    /// writes guest memory through that pointer directly, completely
    /// bypassing `read_byte`/`write_byte`/`read_word`/... above -- which
    /// is exactly where every shadow-map check lives. If `fast_mem` kept
    /// returning `Some` once sanitizing was turned on, the JIT would
    /// silently defeat every single check this feature exists to
    /// perform, and a `--sanitize` run would look clean no matter what
    /// the guest actually did. `crate::memory`'s `--sanitize` wiring
    /// also forces the JIT off outright (`M68kCpu::set_jit(false)`) for
    /// the same reason, belt-and-braces; this `None` is what makes that
    /// actually load-bearing rather than merely a hint the JIT could
    /// ignore.
    // The same reasoning applies to an installed `StorePort` (the
    // `--uae-debug` port): a raw-pointer store would skip the
    // interception in `write_byte`/`write_word`/`write_long` above.
    fn fast_mem(&mut self) -> Option<m68k::FastMem> {
        if self.shadow().is_some() || self.has_store_ports() {
            return None;
        }
        let len = AddressSpace::len(self) as u32;
        Some(m68k::FastMem {
            ptr: self.as_mut_slice().as_mut_ptr(),
            base: 0,
            len,
        })
    }

    /// The extra RAM segments of a non-contiguous layout (issue #332),
    /// as the JIT's additional direct-memory windows: plain RAM with no
    /// side effects, so the same contract as [`Self::fast_mem`] and the
    /// same gating (a sanitizer shadow map or a store port means every
    /// store must reach the bus, so no direct window at all). The crate
    /// takes at most [`m68k::MAX_FAST_MEM_REGIONS`], so with more
    /// segments than that the largest get the windows (the likeliest to
    /// be hot); the rest are served by the bus methods, which are
    /// always correct, just slower. [`FlatMemory::window_segments_mut`]
    /// has them in that order already: the crate asks once per batch,
    /// which without the JIT is one instruction.
    fn fast_mem_regions(&mut self) -> [Option<m68k::FastMemRegion>; m68k::MAX_FAST_MEM_REGIONS] {
        let mut out = [None; m68k::MAX_FAST_MEM_REGIONS];
        if self.shadow().is_some() || self.has_store_ports() {
            return out;
        }
        for (slot, (base, ptr, len)) in out.iter_mut().zip(self.window_segments_mut()) {
            *slot = Some(m68k::FastMemRegion {
                ptr,
                base,
                len,
                writable: true,
            });
        }
        out
    }
}

/// What misaligned reads and writes cost on `cpu_type`. The `m68k` crate's
/// timing tables are for aligned accesses, and it leaves the rest to the
/// bus.
fn misaligned_costs(cpu_type: CpuType) -> (MisalignedCost, MisalignedCost) {
    let cost = |boundary, clocks| MisalignedCost { boundary, clocks };
    match cpu_type {
        // A second bus cycle (MC68020UM, Table 5-6), which takes three
        // clocks without wait states (MC68020UM, 9.5).
        CpuType::M68EC020 | CpuType::M68020 => (cost(4, 3), cost(4, 3)),
        // A second bus cycle (MC68030UM, Table 7-6), which takes two
        // clocks.
        CpuType::M68EC030 | CpuType::M68030 => (cost(4, 2), cost(4, 2)),
        // Another cache access, where a read gets 8 bytes and a write is
        // within a 16-byte line (MC68040UM, 4.1).
        CpuType::M68EC040 | CpuType::M68LC040 | CpuType::M68040 => (cost(8, 1), cost(16, 1)),
        // MC68060UM, 10.2, gives the clocks, but not that only an access that
        // crosses a longword takes them. That is measured, on an A3000 with a
        // TF4060 (68060 at 50 MHz, 2026-12-11): word and longword reads and
        // writes at offsets 0 to 3 and across a line. `misaligned.py` and
        // `a3000-misaligned.txt` in tools/bench060 of
        // https://github.com/tinic/m68k-rs/tree/amiga-timing.
        CpuType::M68060 => (cost(4, 1), cost(4, 2)),
        _ => Default::default(),
    }
}

/// A [`Cpu`] implementation backed by the `m68k` crate's `CpuCore`.
///
/// [`M68kCpu::new`] emulates a plain M68000 with no FPU (`fpu_present =
/// false`) -- the lowest common denominator every real Kickstart 3.1
/// machine shares, and AmigaOS CLI binaries (this project's target)
/// generally don't need anything past a 68000-level instruction set.
/// [`M68kCpu::with_config`] picks a different [`CpuType`]/FPU presence
/// for the rare binary that does (the CLI's `--cpu`/`--fpu` flags).
pub struct M68kCpu {
    core: CpuCore,
    /// Whether [`Cpu::run`] should batch-execute via
    /// [`m68k::CpuCore::run_batch`] (the crate's trace JIT) instead of
    /// stepping one instruction at a time. Defaults to `false` -- the
    /// plain interpreter remains this runtime's correctness reference
    /// (see the CLI's `--jit`/`--no-jit` flags); set with
    /// [`Self::set_jit`].
    jit: bool,
    /// The clock rate (in Hz) [`Self::run_via_cycles`] is deriving
    /// emulated time from, if `--clock-mhz` was given -- `Some` makes
    /// [`Cpu::run`] switch from `run_batch` to
    /// [`m68k::CpuCore::run_for_cycles`] entirely, ignoring [`Self::jit`]
    /// (see [`Self::set_clock_mhz`]'s doc for why the two are mutually
    /// exclusive at the CLI layer). `None` (the default) is this
    /// backend's behavior before issue #102: no cycle counting at all,
    /// `run_batch` as always.
    clock_hz: Option<f64>,
    /// The run's clock ([`crate::runclock`]): emulated time under
    /// `--clock-mhz`, which this publishes the cycle count to after every
    /// batch and which adds the idle time skipped while every task waits.
    clock: crate::runclock::RunClock,
    /// Real m68k cycles consumed so far by [`Self::run_via_cycles`] --
    /// see [`Cpu::emulated_cycles`]. Only advanced while
    /// [`Self::clock_hz`] is `Some`; stays `0` otherwise, matching
    /// [`Cpu::emulated_cycles`]'s documented "0 means never asked"
    /// default.
    cycles: u64,
    /// Instructions retired so far by [`Self::run_via_cycles`] -- see
    /// [`Cpu::emulated_instructions`]. Advanced under exactly the same
    /// condition as [`Self::cycles`], and from the same
    /// `CycleBatchResult`, so the two are always counted over the same
    /// span of execution and their ratio is meaningful.
    instructions: u64,
    /// `--timeout`/`--max-instructions` (issue #453), when either is set:
    /// see [`Cpu::set_run_limits`]. `None` keeps the batch loop exactly
    /// as it was.
    limits: Option<crate::cpu::RunLimits>,
    /// Instructions this CPU may still run under [`Self::limits`] before
    /// it next looks at the shared count and the stop flag -- kept
    /// locally so the interpreter's one-instruction batches don't touch
    /// an atomic each time. `0` means "check now".
    allowance: u32,
    /// Instructions run since the shared count was last updated.
    unpublished: u32,
    /// Stop conditions of [`Cpu::run_watched`].
    watch: Watch,
    /// Whether [`Self::limits`] is set, [`Self::watch`] is active or
    /// [`Self::preempt_deadline`] is set, kept as one flag because
    /// [`Self::limited_batch`] tests it once per batch, which under
    /// `--no-jit` is once per guest instruction.
    limited: bool,
    /// [`Cpu::set_preempt_deadline`] (issue #461): checked against the
    /// clock every [`LIMIT_CHECK_BATCH`] instructions, through the same
    /// [`Self::allowance`] the run limits use, so a spinning guest costs
    /// one `Instant::now()` per check batch and nothing per instruction.
    preempt_deadline: Option<std::time::Instant>,
    /// Execution profile and coverage collection, if `--profile` or
    /// `--coverage` asked for it (issue #456). See [`crate::profile`].
    profiler: Option<Box<crate::profile::Profiler>>,
    /// The instruction [`Self::profile_note`] saw start and has not yet
    /// charged: its address, what it was, and the cycle count before it.
    profile_pending: Option<(u32, ControlFlowOp, u64)>,
}

/// Reason for [`M68kCpu::limited_batch`] to end the batch loop. Kept
/// small: one is returned per guest instruction under `--no-jit`.
#[derive(Debug, Clone, Copy)]
enum BatchStop {
    /// One of [`M68kCpu::limits`] was reached.
    Limit(crate::cpu::LimitKind),
    /// The program counter is one of [`Watch::pcs`].
    WatchedPc,
    /// [`Watch::budget`] is exhausted.
    BudgetExhausted,
    /// [`M68kCpu::preempt_deadline`] has passed.
    Preempt,
    /// [`Watch::new_site`] is set.
    SanitizerViolation,
}

/// Stop conditions of [`Cpu::run_watched`]. Persistent, to reuse the
/// allocation of [`Self::pcs`]: a debugger calls `run_watched` after
/// every library call.
#[derive(Debug, Default)]
struct Watch {
    /// Set while `run_watched` runs.
    active: bool,
    /// Stop before the instruction at any of these addresses. Sorted, for
    /// a binary search before every instruction.
    pcs: Vec<u32>,
    /// Stop once this many more instructions have retired.
    budget: u64,
    /// Count one retired instruction before the next batch. Set after
    /// every batch, and initially for [`WatchStart::AfterTrap`].
    completed: bool,
    /// Compare the program counter before the next batch. Set after
    /// every batch, and initially unless the start is
    /// [`WatchStart::Resume`].
    compare: bool,
    /// The sanitizer's flag for a pending new-site violation
    /// ([`crate::sanitize::ShadowMap::new_site_flag`]), when there is a
    /// shadow map. When set, the run stops before the next instruction.
    /// Tested here rather than in the batch loop's sanitizer hook, whose
    /// code an unsanitized `--no-jit` run executes too.
    new_site: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl M68kCpu {
    /// Creates a new M68000 core with no FPU -- shorthand for
    /// [`Self::with_config`]`(CpuType::M68000, false)`. See this
    /// struct's doc comment for why that's the default.
    pub fn new() -> Self {
        Self::with_config(CpuType::M68000, false)
    }

    /// Enables or disables the batch-execution (`run_batch`/trace JIT)
    /// path for [`Cpu::run`] -- see [`Self::jit`]'s field doc and the
    /// CLI's `--jit`/`--no-jit` flags. Off by default.
    pub fn set_jit(&mut self, jit: bool) {
        self.jit = jit;
    }

    /// Installs (`Some(mhz)`) or clears (`None`) an emulated clock rate
    /// for `timer.device`'s `ReadEClock` -- the CLI's `--clock-mhz`
    /// flag (issue #102). `mhz` is a clock rate in megahertz (fractional
    /// values allowed, e.g. Copperline's own A600/Gayle configuration
    /// models a 25 MHz 68000 as `clock_mhz = 25.0`); stored internally
    /// as a plain Hz rate so [`Self::run_via_cycles`] and
    /// [`crate::exectask::read_eclock_handler`] don't need to repeat the
    /// `* 1_000_000.0` conversion.
    ///
    /// The point of this mode is reproducible, host-load-independent
    /// compiler A/B benchmarks: [`Cpu::run`]'s normal
    /// [`m68k::CpuCore::run_batch`] path (`--jit` or not) never surfaces
    /// a cycle count at all (see this module's docs on why
    /// `m68k::BatchResult` has no `cycles` field), so with `Some` here
    /// [`Cpu::run`] switches to [`Self::run_via_cycles`] instead, which
    /// calls [`m68k::CpuCore::run_for_cycles`] -- the crate's
    /// transaction-exact, `precise_bus`-stepping path -- and accumulates
    /// the real cycle counts it returns into [`Self::cycles`]
    /// ([`Cpu::emulated_cycles`]). `read_eclock_handler` then reports
    /// `cycles / hz` seconds of *emulated* time instead of host
    /// wall-clock time.
    ///
    /// This is unconditional and mutually exclusive with the JIT at the
    /// CLI layer (`main.rs` refuses `--clock-mhz` together with an
    /// explicit `--jit`), not something this method itself arbitrates:
    /// `run_batch`'s trace JIT has nothing a cycle count could be
    /// derived from, so there is no sensible way to honor both at once.
    /// Note this is *unlike* `--sanitize` forcing the JIT off on its own
    /// (see [`AddressBus::fast_mem`]'s doc on `FlatMemory`) -- there,
    /// forcing is safe because `--no-jit` is an exact, not merely
    /// approximate, substitute for what `--sanitize` needs. Here there
    /// is no such fallback (`run_batch` has literally no cycle count to
    /// hand back under any configuration), so the CLI refuses the
    /// combination outright rather than silently picking a winner.
    ///
    /// `--clock-mhz` is *also* refused together with `--sanitize`, for
    /// a related but distinct reason: [`Self::run_via_cycles`] (the path
    /// this switches [`Cpu::run`] to) never calls the sanitizer's
    /// per-instruction hooks at all, so combining the two wouldn't just
    /// be imprecise, it would leave the shadow call stack and below-`A7`
    /// tracking silently stale while `--sanitize` still reports as if
    /// everything had been checked -- see `main.rs`'s
    /// `check_clock_mhz_sanitize` for the CLI-layer refusal and
    /// [`Self::run_via_cycles`]'s own doc for the mechanical reason.
    ///
    /// Roughly 2.2x slower than `--no-jit` and 7x slower than `--jit` in
    /// measurement (CoreMark 1.0, `~/src/external/coremark/
    /// coremark.amiga`, `--cpu 68020`, host wall-clock throughput:
    /// ~217 iterations/sec for `--no-jit`, ~97 for `--clock-mhz 25`,
    /// ~680 for `--jit` -- see [`Self::run_via_cycles`]'s doc for the
    /// full measurement methodology), which is expected and not a bug
    /// to chase -- `run_for_cycles` tracks cycle-accurate bus/prefetch
    /// state that this otherwise non-cycle-accurate runtime never
    /// needed before. Opt-in, for benchmarking only.
    pub fn set_clock_mhz(&mut self, mhz: Option<f64>) {
        // A rate that is not a positive number is no rate: the CPU's cycle
        // path and the run clock must agree on whether time is emulated.
        self.clock_hz = mhz
            .filter(|mhz| mhz.is_finite() && *mhz > 0.0)
            .map(|mhz| mhz * 1_000_000.0);
        self.clock.set_hz(self.clock_hz);
    }

    /// Flips the `m68k` crate's `CpuCore::emulate_unimplemented_060` flag
    /// -- the CLI's `--fpsp` (issue #129). `false` (this struct's
    /// default, via [`Self::new`]/[`Self::with_config`]) matches real
    /// 68060 hardware: the instructions a real 68060 removed from
    /// silicon -- most FPU transcendentals (FSIN/FCOS/FATAN/FETOX/FLOGN/
    /// FMOD/FSCALE/FGETEXP/FGETMAN/FSINCOS/...) plus a handful of
    /// integer ops (MOVEP, CHK2/CMP2, misaligned CAS/CAS2, 64-bit
    /// MUL/DIV) -- take an "unimplemented instruction" exception instead
    /// of executing, exactly as on real silicon; a real AmigaOS machine
    /// only keeps 68040-FP-targeted binaries working because
    /// `68060.library`'s FPSP/ISP kernels install exception-vector
    /// handlers at boot (via `SetPatch`) to emulate them in software --
    /// something volamos, with no persistent cross-process boot state,
    /// has no equivalent of (see issue #129's discussion of why loading
    /// a real `68060.library` isn't viable here).
    ///
    /// `true` instead asks the crate to execute those same instructions
    /// natively, using its own built-in reference implementation
    /// (`m68k::fpu::transcendental` backing the FPU subset) rather than
    /// trapping -- an opt-in convenience for running an unmodified
    /// 68040-FP binary under `--cpu 68060` without needing any real
    /// `68060.library`/`fpsp.library` file or persistent boot state.
    /// Deliberately **not** the default: real-hardware-faithful trapping
    /// is what every other `--cpu` model already does here, and this
    /// flag only exists to override that, one run at a time.
    pub fn set_emulate_unimplemented_060(&mut self, on: bool) {
        self.core.emulate_unimplemented_060 = on;
    }

    /// As [`Self::set_emulate_unimplemented_060`], but for the `m68k`
    /// crate's analogous `CpuCore::emulate_unimplemented_040` gate
    /// (added in crate v0.16.0, issue #217/upstream #225): the real
    /// 68040's FPU silicon drops the transcendentals (FSIN/FCOS/FETOX/
    /// FLOGN/...) plus FINT/FINTRZ/FSCALE -- a smaller, differently
    /// composed set than the 68060's (e.g. FABS/FNEG/FSQRT *are* 68040
    /// hardware; FINT/FINTRZ are 68040-trapped but 68060-native) -- and
    /// `68040.library`'s own FPSP emulates them in software via
    /// `SetPatch`, exactly paralleling `68060.library`'s role for the
    /// 060 trap gate above.
    ///
    /// **The default polarity is inverted from the 060 gate** -- easy
    /// to get backwards, so read carefully. Upstream's own
    /// `CpuCore::emulate_unimplemented_040` defaults to `true` (native
    /// execution, no trap) for its own backward compatibility: a crate
    /// consumer already configuring `CpuType::M68040` before this flag
    /// existed must see no behavior change. Real-hardware-faithful
    /// trapping is what volamos wants as *its* default regardless
    /// (matching every other `--cpu` model, 060 included) -- so unlike
    /// [`Self::set_emulate_unimplemented_060`] (which only needs
    /// calling to *override* the crate's own already-correct-for-
    /// volamos `false` default), this one must be called
    /// unconditionally on every `M68kCpu` construction path that cares
    /// about `--cpu 68040`, `on` or not, specifically to flip the
    /// crate's default down to `false` -- never just left alone.
    pub fn set_emulate_unimplemented_040(&mut self, on: bool) {
        self.core.emulate_unimplemented_040 = on;
    }

    /// Flips the `m68k` crate's `CpuCore::emulate_data_traps_040` and
    /// `emulate_data_traps_060` -- the CLI's `--fpsp=data`. With
    /// [`Self::set_emulate_unimplemented_040`]/`_060` off, the CPU model
    /// does only the part of the 68040/68060 software package that
    /// depends on the operands: a denormalized or unnormalized operand
    /// (M68040UM 9.6.2, M68060UM 6.5.2), and the overflow and underflow
    /// these FPUs trap on even when disabled in the FPCR (M68040UM
    /// 9.7.4.2 and 9.7.5.2, M68060UM 6.6). The instructions the CPU lacks,
    /// `FMOVECR` and packed decimal still trap. A compiler can't keep a
    /// program's values from needing the former, but must never emit the
    /// latter for `-m68040`/`-m68060`: a test run with this catches a
    /// compiler that does, without failing on correct code.
    pub fn set_emulate_data_traps(&mut self, on: bool) {
        self.core.emulate_data_traps_040 = on;
        self.core.emulate_data_traps_060 = on;
    }

    /// Creates a new core for `cpu_type`, with `fpu_present` controlling
    /// whether F-line (coprocessor ID 1) opcodes execute as real FPU
    /// instructions or trap out to [`Cpu::take_hardware_exception`] --
    /// see that method's doc comment for the guest-visible difference
    /// (a real, well-behaved AmigaOS program probes for an FPU exactly
    /// this way, expecting the trap when one isn't fitted).
    ///
    /// `fpu_present` only matters for `cpu_type` `M68020` and later: the
    /// `m68k` crate models pre-68020 CPUs as having no coprocessor
    /// interface at all (matching real 68000/68010 hardware), so F-line
    /// always traps on those regardless of this flag.
    ///
    /// Registers and the program counter start at `0`; callers are
    /// expected to set up the initial PC and stack pointer (typically via
    /// [`Cpu::set_pc`] and [`Cpu::set_address_register`] on A7) before
    /// running guest code; see this module's docs for the reserved
    /// low-memory trap table region guest code must be loaded above.
    ///
    /// This deliberately does *not* perform the m68k hardware reset
    /// sequence (which reads the initial SSP/PC from guest addresses 0
    /// and 4): those addresses are reserved for the fake library jump
    /// table, not a real reset vector.
    pub fn with_config(cpu_type: CpuType, fpu_present: bool) -> Self {
        let mut core = CpuCore::new();
        core.set_cpu_type(cpu_type);
        core.fpu_present = fpu_present;
        core.reset_soft();
        // A booted 68060 Amiga has superscalar dispatch on: the crate
        // documents `PCR.ESS` as "set by 68060.library at boot; reset
        // state is scalar", and the crate's cycle model only pairs
        // instructions (and only lets `--cache` matter) once it's set.
        // volamos has no boot sequence to run 68060.library, so it
        // starts in the post-boot state -- the same stance as
        // `AFF_68881|AFF_68882` on 68040/68060 (issue #175). Affects
        // reported cycle counts only (`--clock-mhz`), never results.
        //
        // The same goes for `CACR`. The real 68060.library's init code
        // (disassembled from the shipped `Libs/68060.library`, at the
        // routine that runs once in supervisor mode) does, in order:
        // `ori.l #$20000000,cacr` (ESB, store buffer), `cinva bc`, clear
        // CABC, `ori.l #$00800000,cacr` (EBC, branch cache), then
        // `ori.l #1,pcr` (ESS). Of those only EBC changes what the crate
        // models -- it gates branch folding and misprediction costs in
        // `branch_cost_060` -- but a guest that reads CACR back with
        // `movec` should see what a booted machine holds. EIC/EDC are set
        // because `CACHE_BITS_DEFAULT` already reports both caches on to
        // `CacheControl()`. A guest `movec` to CACR still reaches the
        // crate natively, and 68060.library's own `CacheControl` patch
        // only ever touches EDC/EIC, so nothing there can switch EBC.
        if cpu_type == CpuType::M68060 {
            use m68k::core::cpu::{
                CACR_060_EBC, CACR_060_EDC, CACR_060_EIC, CACR_060_ESB, PCR_ESS,
            };
            core.pcr |= PCR_ESS;
            core.cacr |= CACR_060_EDC | CACR_060_EIC | CACR_060_ESB | CACR_060_EBC;
        }
        Self {
            core,
            jit: false,
            clock_hz: None,
            clock: crate::runclock::RunClock::host(),
            cycles: 0,
            instructions: 0,
            limits: None,
            preempt_deadline: None,
            allowance: 0,
            unpublished: 0,
            watch: Watch::default(),
            limited: false,
            profiler: None,
            profile_pending: None,
        }
    }

    /// How many instructions the next batch may run: `want`, unless
    /// something limits it, or the reason to stop instead.
    ///
    /// Under an active [`Self::watch`] a batch is one instruction, and
    /// this counts the retired instruction and compares the program
    /// counter before each batch. [`WatchStart`] decides both for the
    /// first batch.
    ///
    /// Under [`Self::limits`], `want` is cut down to this CPU's
    /// [`Self::allowance`]. An exhausted allowance is renewed from the
    /// shared state -- at most [`LIMIT_CHECK_BATCH`], and no more than is
    /// left of the budget.
    ///
    /// `#[inline(always)]` for the fast path, a single test in an
    /// unlimited run: without it the compiler stopped inlining this
    /// function once the watch was added, which cost an ordinary
    /// `--no-jit` run 0.8% more host instructions.
    #[inline(always)]
    fn limited_batch(&mut self, want: u32, mem: &FlatMemory) -> Result<u32, BatchStop> {
        if !self.limited {
            return Ok(want);
        }
        self.limited_batch_slow(want, mem)
    }

    /// Per-instruction check of an active [`Self::watch`]: counts the
    /// retired instruction, compares the program counter, and checks the
    /// budget.
    fn watch_check(&mut self) -> Result<(), BatchStop> {
        let watch = &mut self.watch;
        if watch.completed {
            watch.budget = watch.budget.saturating_sub(1);
        }
        // Before the comparison and the budget: a step over the
        // instruction reports the violation, and a breakpoint on the next
        // one is still compared when the caller resumes.
        if watch
            .new_site
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(BatchStop::SanitizerViolation);
        }
        if watch.compare && watch.pcs.binary_search(&self.core.pc).is_ok() {
            return Err(BatchStop::WatchedPc);
        }
        if watch.budget == 0 {
            return Err(BatchStop::BudgetExhausted);
        }
        watch.completed = true;
        watch.compare = true;
        Ok(())
    }

    /// Slow path of [`Self::limited_batch`].
    #[inline(never)]
    fn limited_batch_slow(&mut self, want: u32, mem: &FlatMemory) -> Result<u32, BatchStop> {
        if self.profiler.is_some() {
            return self.limited_batch_profiled(mem);
        }
        self.limited_batch_checks(want)
    }

    /// [`Self::limited_batch_slow`] with a profile being collected, kept out
    /// of line so the other runs that come through the slow path (those with
    /// a limit) keep its shape.
    #[inline(never)]
    fn limited_batch_profiled(&mut self, mem: &FlatMemory) -> Result<u32, BatchStop> {
        // The instruction before this call has run: charge it from the
        // state it left, before any check below can stop the run and let
        // the host change that state.
        self.profile_flush(Some(mem));
        // One instruction per batch. Only once every check has passed is
        // the next instruction certain to run, so it is noted last.
        let allowed = self.limited_batch_checks(1)?;
        self.profile_note(mem);
        Ok(allowed)
    }

    /// [`Self::limited_batch_slow`]'s checks: the watch, the run limits and
    /// the preempt deadline.
    #[inline(always)]
    fn limited_batch_checks(&mut self, mut want: u32) -> Result<u32, BatchStop> {
        use std::sync::atomic::Ordering;
        if self.watch.active {
            self.watch_check()?;
            want = 1;
        }
        if self.limits.is_none() && self.preempt_deadline.is_none() {
            return Ok(want);
        }
        if self.allowance == 0 {
            if let Some(deadline) = self.preempt_deadline
                && self.clock.now() >= deadline
            {
                return Err(BatchStop::Preempt);
            }
            let mut allowance = LIMIT_CHECK_BATCH;
            if self.limits.is_some() {
                self.publish();
                let limits = self.limits.as_ref().expect("checked above");
                if limits
                    .stop
                    .as_ref()
                    .is_some_and(|s| s.load(Ordering::Relaxed))
                {
                    return Err(BatchStop::Limit(crate::cpu::LimitKind::Stopped));
                }
                if let Some(max) = limits.max_instructions {
                    let left = max.saturating_sub(limits.used.load(Ordering::Relaxed));
                    if left == 0 {
                        return Err(BatchStop::Limit(crate::cpu::LimitKind::Instructions));
                    }
                    allowance = allowance.min(u32::try_from(left).unwrap_or(u32::MAX));
                }
            }
            self.allowance = allowance;
        }
        Ok(want.min(self.allowance))
    }

    /// Maps a [`BatchStop`] to the [`StopReason`] [`Cpu::run`] returns.
    fn batch_stop_reason(&self, stop: BatchStop) -> StopReason {
        match stop {
            BatchStop::Limit(kind) => StopReason::LimitReached(kind),
            BatchStop::WatchedPc => StopReason::WatchedPc { pc: self.core.pc },
            BatchStop::BudgetExhausted => StopReason::BudgetExhausted,
            BatchStop::Preempt => StopReason::Preempted,
            BatchStop::SanitizerViolation => StopReason::SanitizerViolation,
        }
    }

    /// Stop reason for a program counter outside memory.
    ///
    /// Under [`Cpu::run_watched`] the instruction that jumped there has
    /// retired, and is counted first. If that exhausts the budget, the
    /// stop is `BudgetExhausted`: a single step over a wild jump
    /// completes, and the next call reports the address.
    ///
    /// The address is not compared against the watch list: there is no
    /// instruction to stop before.
    #[cold]
    fn pc_out_of_bounds(&mut self, pc: u32) -> StopReason {
        if self.watch.active {
            self.watch.compare = false;
            if let Err(stop) = self.watch_check() {
                return self.batch_stop_reason(stop);
            }
        }
        StopReason::PcOutOfBounds { pc }
    }

    /// Recomputes [`Self::limited`].
    fn refresh_limited(&mut self) {
        self.limited = self.limits.is_some()
            || self.watch.active
            || self.preempt_deadline.is_some()
            || self.profiler.is_some();
    }

    /// Counts `n` retired instructions, which took `cost` out of
    /// [`Self::allowance`]: `n` itself for a `run_batch` batch, the
    /// cycles for a `--clock-mhz` one -- never less than `n`, since
    /// every instruction takes at least one cycle. Charging cycles there
    /// keeps the interval between checks about one batch long instead
    /// of a tail of ever-smaller ones, while the allowance still never
    /// exceeds the instructions left.
    fn spend(&mut self, n: u32, cost: u32) {
        if self.limits.is_some() || self.preempt_deadline.is_some() {
            self.allowance = self.allowance.saturating_sub(cost.max(n));
        }
        if self.limits.is_some() {
            self.unpublished = self.unpublished.saturating_add(n);
        }
    }

    /// Adds [`Self::unpublished`] to the shared count and gives up the
    /// rest of the allowance: done whenever [`Cpu::run`] returns, since
    /// another CPU sharing the limits (a `System()` child) may run
    /// before this one runs again.
    fn publish(&mut self) {
        if let Some(limits) = &self.limits {
            limits.used.fetch_add(
                u64::from(self.unpublished),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        self.unpublished = 0;
        self.allowance = 0;
    }

    /// Records in the shared [`crate::cpu::RunLimits::phase`] that this
    /// CPU is entering or leaving guest code: once as [`Cpu::run`] starts
    /// and once as it returns, so the count's parity says which side the
    /// run is on. Two relaxed atomic adds per library call, and none at
    /// all without limits.
    fn switch_phase(&self) {
        if let Some(limits) = &self.limits {
            limits
                .phase
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// [`Cpu::run`]'s batch loop, which [`Cpu::run`] follows with
    /// [`Self::publish`] however it stopped.
    fn run_batches(&mut self, mem: &mut FlatMemory) -> StopReason {
        // `--clock-mhz` (issue #102) takes over the whole run loop: see
        // `Self::run_via_cycles`'s doc for why `run_batch` (`self.jit`
        // either way) can't participate in cycle-derived `ReadEClock`
        // timing at all, and why the CLI refuses to let both be
        // requested at once rather than picking a winner here.
        if self.clock_hz.is_some() {
            return self.run_via_cycles(mem);
        }

        use m68k::BatchExit;

        // An installed shadow map forces batches of one instruction even
        // with the JIT requested. `fast_mem` returning `None` already
        // keeps the *checks* correct under a large batch, but the PC
        // published below is only republished once per batch, so a
        // multi-instruction batch would attribute every violation in it
        // to the batch's first PC -- a silently misleading report, which
        // for a debugging tool is worse than a slow one. The CLI also
        // forces `--sanitize` to turn the JIT off, but deriving it here
        // too means a caller that installs a shadow map directly
        // (bypassing the CLI) still gets precise attribution rather
        // than depending on remembering to pair the two flags.
        // `--profile`/`--coverage` need every instruction seen on its own, as
        // the sanitizer does: one per batch, whatever `--jit` says.
        let max_instructions = if self.jit
            && mem.shadow().is_none()
            && !mem.has_store_ports()
            && self.profiler.is_none()
        {
            // Not `u32::MAX`: with no run limit to cut a batch short, a jump to
            // unmapped memory would execute its zero words (`ORI.B #0,D0`) for
            // billions of instructions -- about 20 s -- and wrap into low memory
            // before the mapped-PC check above ran again. The PC is checked every
            // `LIMIT_CHECK_BATCH` instructions instead (issue #655).
            LIMIT_CHECK_BATCH
        } else {
            1
        };

        loop {
            let pc = self.pc();
            // Two bytes: an opcode word. Mapped means in any RAM segment,
            // not just below the primary one's length (issue #332).
            if !AddressSpace::is_mapped(mem, pc, 2) {
                return self.pc_out_of_bounds(pc);
            }
            let max_instructions = match self.limited_batch(max_instructions, mem) {
                Ok(n) => n,
                Err(stop) => return self.batch_stop_reason(stop),
            };
            // See `Cpu::step`'s matching comment -- same "publish before
            // executing" reasoning applies per batch here.
            if let Some(shadow) = mem.shadow_mut() {
                shadow.set_current_pc(pc);
            }
            // With a shadow map installed `max_instructions` is 1 (see
            // above), so these per-instruction hooks really do bracket
            // exactly one instruction here, same as in `step`. They are
            // no-ops when no shadow map is installed, which is what
            // keeps the unsanitized batch path untouched.
            let op = self.sanitize_before_instruction(mem, pc);
            let result = self.core.run_batch(mem, max_instructions, &[]);
            self.sanitize_after_instruction(mem, op);
            self.spend(result.instructions, result.instructions);
            match result.exit {
                BatchExit::BudgetExhausted => continue,
                BatchExit::Stopped => return StopReason::Halted,
                BatchExit::WatchedPc { .. } => {
                    unreachable!("no watch_pcs are ever passed to run_batch")
                }
                BatchExit::BoundaryRequested => {
                    unreachable!(
                        "FlatMemory never overrides batch_boundary, whose default \
                         implementation always returns false"
                    )
                }
                BatchExit::AlineTrap { opcode } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::ALine { opcode },
                        pc: self.core.ppc,
                    });
                }
                BatchExit::FlineTrap { opcode } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::FLine { opcode },
                        pc: self.core.ppc,
                    });
                }
                BatchExit::TrapInstruction { trap_num } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::Trap { trap_num },
                        pc: self.core.ppc,
                    });
                }
                BatchExit::Breakpoint { bp_num } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::Breakpoint { bp_num },
                        pc: self.core.ppc,
                    });
                }
                BatchExit::IllegalInstruction { opcode } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::Illegal { opcode },
                        pc: self.core.ppc,
                    });
                }
            }
        }
    }
}

/// The longest batch [`Cpu::run`] runs while [`M68kCpu::limits`] is set,
/// so a raised stop flag is seen within this many instructions of being
/// raised (`a_raised_stop_flag_is_seen_within_one_check_batch` pins
/// that), without the check costing anything a JIT-compiled loop would
/// notice. Without limits a batch is unbounded, as before.
///
/// How long that many instructions take is only the latency of a
/// `--timeout`, never its diagnosis: the watchdog tells a slow guest
/// from a blocked one by [`crate::cpu::RunLimits::phase`], not by how
/// soon the flag is seen (issue #471). The one measurement on record is
/// about 30 ms in an unoptimized build (#470); a release build has not
/// been measured, and `--sanitize` runs are much slower, since each
/// instruction is a batch of its own with shadow work around it.
const LIMIT_CHECK_BATCH: u32 = 1 << 16;

/// How many bytes of guest address space `cpu_type` can actually reach
/// (issue #98): `0x100_0000` (16 MiB) for the models with a 24-bit
/// address bus -- the 68000 and 68010 -- and the full `0x1_0000_0000`
/// for the 32-bit ones.
///
/// This exists because an address space *larger* than this is not merely
/// wasteful, it is broken: the guest stack sits at the top of the
/// address space, so a 32 MiB space on a 68000 puts `A7` somewhere the
/// CPU cannot express. The address wraps to 24 bits, a `JSR` into a
/// library pushes its return address into low memory instead, and the
/// `RTS` pops whatever happened to be there -- which is faithful to the
/// hardware, and useless. The CLI rejects that combination up front
/// rather than letting a program die several calls later with a
/// baffling "continuation stub trapped" message; see the `--ram` doc in
/// `main.rs`.
///
/// **Asked of the `m68k` crate rather than hardcoded here.** The crate
/// owns `CpuCore::address_mask` and sets it per model, so the one
/// authority on which models wrap is the emulator that does the
/// wrapping. A table duplicated here would be a second source of truth
/// that silently goes stale the next time the crate refines a model --
/// the 68EC020, for instance, has a 24-bit *external* bus on real
/// silicon, which the crate does not currently model, and volamos
/// should follow the crate's behavior rather than reject a
/// configuration that demonstrably works today.
pub fn addressable_bytes(cpu_type: CpuType) -> u64 {
    u64::from(address_mask(cpu_type)) + 1
}

/// The bits of an address `cpu_type` puts on its bus: `0x00FF_FFFF` for
/// the 24-bit models (68000, 68010), all ones for the 32-bit ones. Taken
/// from the `m68k` crate like [`addressable_bytes`]; used to mask the
/// addresses native library handlers dereference (see
/// [`crate::memory::FlatMemory::set_address_mask`]).
pub fn address_mask(cpu_type: CpuType) -> u32 {
    let mut core = CpuCore::new();
    core.set_cpu_type(cpu_type);
    core.address_mask
}

/// Whether `cpu_type` performs a long store as two word bus cycles
/// (68000, 68010 and the 68070 -- 16-bit data bus), which is what UAE's
/// debug sprintf port sees and latches (see [`crate::uaedebug`]).
pub fn splits_long_stores(cpu_type: CpuType) -> bool {
    matches!(
        cpu_type,
        CpuType::M68000 | CpuType::M68010 | CpuType::SCC68070
    )
}

impl Default for M68kCpu {
    fn default() -> Self {
        Self::new()
    }
}

impl M68kCpu {
    /// Pre-instruction sanitizer hook: classifies the instruction about
    /// to execute at `pc` and, if it is a subroutine return, validates
    /// the return address still sitting in its stack slot against the
    /// shadow call stack. Returns the classification so
    /// [`Self::sanitize_after_instruction`] knows whether a call just
    /// pushed a frame. A no-op returning [`ControlFlowOp::Other`] when
    /// no shadow map is installed.
    ///
    /// The return address must be checked *before* the instruction
    /// executes, while `A7` still points at the slot holding it -- once
    /// the return has run, the stack pointer has moved past it and the
    /// evidence of corruption is gone.
    ///
    /// The opcode word and the slot are read with
    /// [`FlatMemory::peek_u16`]/[`FlatMemory::peek_u32`], never through
    /// [`AddressSpace`]: these are the sanitizer inspecting memory on
    /// its own behalf, and routing them through the checked path would
    /// both invent violations and heal `Uninit` bytes the guest never
    /// wrote. See those methods' docs.
    fn sanitize_before_instruction(&mut self, mem: &mut FlatMemory, pc: u32) -> ControlFlowOp {
        if mem.shadow().is_none() {
            return ControlFlowOp::Other;
        }

        let opcode = mem.peek_u16(pc);
        let op = m68kops::classify(opcode);

        // Issue #222: a real 68000's `CLR <ea>` reads its memory
        // destination before writing zero (the 68010+ removed this
        // quirk), but the value is discarded and the byte is about to
        // become valid anyway -- not what `--sanitize-uninit` exists to
        // catch. Mark the exemption for exactly this one instruction;
        // `sanitize_after_instruction` clears it unconditionally once
        // the instruction has executed, so it can never leak into the
        // next one. See `ShadowMap::clr_dummy_read_pending`'s doc.
        if self.core.cpu_type == CpuType::M68000
            && m68kops::is_m68000_clr_with_memory_destination(opcode)
            && let Some(shadow) = mem.shadow_mut()
        {
            shadow.set_clr_dummy_read_pending(true);
        }

        // Likewise, a 68000/68010 `MOVEM <ea>,<list>` reads one word past
        // its last register and discards it. In an epilogue's
        // `movem.l (sp)+,...` that word is the frame's first local, often
        // never written. See `ShadowMap::movem_dummy_read`'s doc.
        if matches!(self.core.cpu_type, CpuType::M68000 | CpuType::M68010)
            && let Some((source, long)) = m68kops::movem_to_registers(opcode)
        {
            let mask = mem.peek_u16(pc.wrapping_add(2));
            let base = match source {
                m68kops::MovemSource::Indirect(reg) => self.address_register(AddressRegister(reg)),
                m68kops::MovemSource::Displacement(reg) => {
                    let d16 = mem.peek_u16(pc.wrapping_add(4)) as i16;
                    self.address_register(AddressRegister(reg))
                        .wrapping_add(d16 as u32)
                }
            };
            let size = if long { 4 } else { 2 };
            let dummy = base.wrapping_add(mask.count_ones() * size);
            if let Some(shadow) = mem.shadow_mut() {
                shadow.set_movem_dummy_read(Some(dummy));
            }
        }

        // Supervisor-mode code (an exception handler, a `Supervisor()`
        // routine, `tc_Launch`) runs on the supervisor stack, not the one the
        // sanitizer tracks, and rearranges frames as the CPU libraries do
        // (issue #422): its calls and stack pointer are not the program's, and
        // looking at them would drop the program's own call stack every time
        // it entered one.
        if self.core.get_sr() & 0x2000 != 0 {
            return ControlFlowOp::Other;
        }

        // Where the return address sits relative to A7 differs per
        // instruction, and getting it wrong would compare the wrong
        // bytes and invent corruption reports:
        //
        // - `RTS`/`RTD` pop the PC straight off the top of the stack.
        // - `RTR` pops the condition-code register first, so the return
        //   address is one word further up.
        // - `RTE` returns from an exception, not a subroutine: its
        //   frame is a status word plus PC (and, on 68010+, a
        //   format/vector word), and nothing put it there via `JSR`.
        //   Deliberately not checked -- the shadow call stack's own
        //   reconciliation discards the frames it unwinds.
        let slot_offset = match op {
            ControlFlowOp::Rts | ControlFlowOp::Rtd => Some(0),
            ControlFlowOp::Rtr => Some(2),
            _ => None,
        };
        if let Some(offset) = slot_offset {
            let sp = self
                .address_register(AddressRegister(7))
                .wrapping_add(offset);
            let actual = mem.peek_u32(sp);
            if let Some(shadow) = mem.shadow_mut() {
                shadow.check_return(sp, actual);
            }
        }
        op
    }

    /// Post-instruction sanitizer hook: records a freshly-pushed return
    /// address if `op` was a call, then republishes the stack pointer so
    /// the below-SP poisoning tracks the frame that just appeared or
    /// disappeared.
    ///
    /// Reading the pushed return address back off the stack here --
    /// rather than deriving it from the instruction -- is deliberate,
    /// and is why `crate::m68kops` needs no effective-address decoding
    /// at all. A `JSR`'s target can be any control addressing mode,
    /// with extension words whose length varies (and on 68020+ can nest
    /// through memory indirection), so computing the return address
    /// from the encoding means reimplementing a chunk of the CPU. The
    /// CPU has just done it for us: whatever `A7` now points at *is*
    /// the return address it pushed.
    fn sanitize_after_instruction(&mut self, mem: &mut FlatMemory, op: ControlFlowOp) {
        if mem.shadow().is_none() {
            return;
        }

        if let Some(shadow) = mem.shadow_mut() {
            shadow.set_clr_dummy_read_pending(false);
            shadow.set_movem_dummy_read(None);
        }

        // Only an instruction that finishes in user mode is published. See
        // `sanitize_before_instruction`.
        if self.core.get_sr() & 0x2000 != 0 {
            return;
        }

        let sp = self.address_register(AddressRegister(7));
        if matches!(op, ControlFlowOp::Jsr | ControlFlowOp::Bsr) {
            let pushed = mem.peek_u32(sp);
            if let Some(shadow) = mem.shadow_mut() {
                shadow.record_call(sp, pushed);
            }
        }
        if let Some(shadow) = mem.shadow_mut() {
            shadow.update_stack_pointer(sp);
        }
    }

    /// Profiling's per-instruction work, done where the run loops already
    /// stop to check their limits (see [`Self::limited_batch`]), so a run
    /// without a profile pays nothing for it. [`Self::limited_batch_slow`]
    /// first charges the instruction that has just run
    /// ([`Self::profile_flush`]), then, once the checks have passed, notes
    /// the one about to ([`Self::profile_note`]).
    ///
    /// The one about to run is classified from its opcode, as the sanitizer
    /// does. A library-call word is not noted: the host services it, and the
    /// CPU never runs it. What is noted and never runs -- a `TRAP`, an
    /// illegal instruction -- is dropped when [`Cpu::run`] returns, so
    /// the host's changes to the registers between runs are never charged to
    /// it.
    fn profile_note(&mut self, mem: &FlatMemory) {
        let pc = self.core.pc;
        let opcode = mem.peek_u16(pc);
        if opcode & 0xF000 != 0xA000 {
            self.profile_pending = Some((pc, m68kops::classify(opcode), self.cycles));
        }
    }

    /// Charges the instruction [`Self::profile_note`] has noted, if any: from
    /// the state it left (the program counter and stack pointer after it)
    /// and, under `--clock-mhz`, the cycles it took as the difference of the
    /// running count.
    ///
    /// `mem` is read for what a call pushed, the address it returns to, for
    /// the profile's samples; the run's last instruction is charged without
    /// it, and a call there returns nowhere.
    fn profile_flush(&mut self, mem: Option<&FlatMemory>) {
        let Some((pc, op, cycles_before)) = self.profile_pending.take() else {
            return;
        };
        let new_pc = self.core.pc;
        let sp = self.core.a(7);
        let native = (TRAP_TABLE_BASE..TRAP_TABLE_END).contains(&new_pc);
        let cost = crate::profile::Cost {
            instructions: 1,
            cycles: self.cycles.saturating_sub(cycles_before),
        };
        let ret = match mem {
            Some(mem) if !native && matches!(op, ControlFlowOp::Jsr | ControlFlowOp::Bsr) => {
                mem.peek_u32(sp)
            }
            _ => 0,
        };
        if let Some(profiler) = self.profiler.as_deref_mut() {
            profiler.instruction(pc, cost, op, new_pc, sp, native, ret);
        }
    }

    /// The `--clock-mhz` execution path: runs via
    /// [`m68k::CpuCore::run_for_cycles`] instead of `run_batch`,
    /// accumulating real emulated cycles into [`Self::cycles`] as it
    /// goes -- see [`Self::set_clock_mhz`]'s doc for why this path
    /// exists and what it costs. Only called from [`Cpu::run`], and only
    /// once [`Self::clock_hz`] is `Some`.
    ///
    /// Every trap/halt exit this runtime cares about is surfaced
    /// identically to the `run_batch` path in [`Cpu::run`] below --
    /// [`m68k::CycleBatchExit`] matches [`m68k::BatchExit`] one-for-one
    /// plus one extra variant, `BoundaryRequested` (see below).
    ///
    /// `run_for_cycles`'s budget parameter is a plain `i32`, unlike
    /// `run_batch`'s `u32::MAX`-as-"unbounded" convention, so there is
    /// no single call that can express "run until something interesting
    /// happens" the way the JIT path's batch size does. Each call is
    /// simply capped at `i32::MAX / 2` cycles instead (a hair under a
    /// minute and three quarters of emulated time at a generous 10 MHz;
    /// a longer run is just several batches) and re-issued on
    /// `BudgetExhausted`, exactly mirroring how [`Cpu::run`]'s
    /// `run_batch` loop already treats its own `BudgetExhausted` exit as
    /// "nothing happened yet, keep going".
    ///
    /// This runtime never installs the sanitizer's per-instruction hooks
    /// ([`Self::sanitize_before_instruction`]/
    /// [`Self::sanitize_after_instruction`]) here, which is why the CLI
    /// (`main.rs`'s `check_clock_mhz_sanitize`) refuses `--clock-mhz`
    /// together with `--sanitize` outright rather than letting a caller
    /// combine them: the shadow map's own byte-level checks (routed
    /// through ordinary [`AddressSpace`] reads/writes, which
    /// `run_for_cycles` always uses -- it has no `fast_mem` raw-pointer
    /// fast path to bypass them) would still run, but the return-address
    /// and below-`A7` bookkeeping that needs strict one-instruction
    /// granularity would see many instructions retire between
    /// publications -- a stale shadow call stack and PC-attributed
    /// violations pinned to whatever address happened to be current
    /// several cycle-batches ago, while `--sanitize` still prints a
    /// normal-looking summary as if every instruction had been checked.
    /// A caller that reaches this method directly (bypassing the CLI)
    /// with a shadow map installed gets exactly that silently degraded
    /// behavior -- this method itself does not (and, short of adopting
    /// `run_batch`'s own shadow-map-forces-batches-of-one treatment,
    /// cannot cheaply) guard against it; only the CLI's explicit refusal
    /// does.
    ///
    /// # Measurement methodology (for [`Self::set_clock_mhz`]'s
    ///   perf numbers)
    ///
    /// [CoreMark 1.0](https://github.com/eembc/coremark)
    /// (`~/src/external/coremark/coremark.amiga`, `-O2 -m68020
    /// -msoft-float`), run under `--cpu 68020`. CoreMark self-calibrates
    /// its own iteration count against `ReadEClock`, and self-reports
    /// "iterations/sec" computed from the same clock -- both entirely
    /// valid for `--no-jit`/`--jit` (host wall-clock `ReadEClock`), but
    /// meaningless for `--clock-mhz` (which redefines what `ReadEClock`
    /// measures). So every figure here is host wall-clock throughput
    /// instead: completed iterations (as CoreMark reports them) divided
    /// by real elapsed seconds around the whole process (`time`), three
    /// runs per mode, averaged.
    fn run_via_cycles(&mut self, mem: &mut FlatMemory) -> StopReason {
        use m68k::CycleBatchExit;

        // Half of `i32::MAX`, not all of it: the crate finishes the instruction
        // that exhausts the budget, so `cycles_remaining` ends a few cycles
        // *below* zero, and the batch's count (`initial - remaining`) does not
        // fit an `i32`. m68k 0.18.4 wrapped it negative, so `max(0)` below made
        // the whole batch free (a program that ran 2^31 cycles with no library
        // call lost all of them, issue #621); 0.19.0 saturates, which drops
        // only the overshoot, up to one instruction's cycles, from the total
        // and from `ReadEClock`. With room to spare neither can happen and
        // the total is exact.
        const CYCLE_BUDGET: i32 = i32::MAX / 2;

        let (read, write) = misaligned_costs(self.core.cpu_type);
        mem.set_misaligned_costs(read, write);

        loop {
            let pc = self.pc();
            // Two bytes: an opcode word. Mapped means in any RAM segment,
            // not just below the primary one's length (issue #332).
            if !AddressSpace::is_mapped(mem, pc, 2) {
                return self.pc_out_of_bounds(pc);
            }
            // With limits, a batch is at most as many *cycles* as there
            // are instructions left: every instruction takes at least
            // one cycle, so the budget is never overshot, and it ends
            // exactly where the interpreter's would.
            let budget = match self.limited_batch(CYCLE_BUDGET as u32, mem) {
                Ok(n) => n as i32,
                Err(stop) => return self.batch_stop_reason(stop),
            };
            let result = self.core.run_for_cycles(mem, budget);
            self.spend(
                result.instructions,
                u32::try_from(result.cycles.max(0)).unwrap_or(u32::MAX),
            );
            // `cycles` is documented as "actual CPU cycles consumed" for
            // a positive budget, so this is never negative in practice;
            // `max(0)` is just cheap insurance against ever underflowing
            // the u64 accumulator if that documented behavior changes.
            self.cycles = self.cycles.saturating_add(result.cycles.max(0) as u64);
            // --mem-wait (issue #148): the crate has no way for a bus to
            // hand wait states back to the core (`AddressBus::sync` is
            // outbound only, and isn't called above the 68010), so the
            // data-cache/memory-latency model accumulates its charge in
            // `FlatMemory` and this -- the owner of the cycle total --
            // folds it in. So does the charge for misaligned accesses.
            self.cycles = self.cycles.saturating_add(mem.take_mem_timing_clocks());
            self.clock.publish_cycles(self.cycles);
            self.instructions = self
                .instructions
                .saturating_add(u64::from(result.instructions));
            match result.exit {
                CycleBatchExit::BudgetExhausted => continue,
                // volamos's `FlatMemory` implements no `sync`/bus-
                // boundary-request mechanism at all (see this module's
                // `AddressBus` impl), so nothing volamos ever hands the
                // `m68k` crate as a bus can actually produce this exit.
                // If a future crate version ever raised one anyway, the
                // only sane response is the same as `BudgetExhausted`:
                // there is no trap/halt to report, so just keep running.
                CycleBatchExit::BoundaryRequested => continue,
                CycleBatchExit::Stopped => return StopReason::Halted,
                CycleBatchExit::AlineTrap { opcode } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::ALine { opcode },
                        pc: self.core.ppc,
                    });
                }
                CycleBatchExit::FlineTrap { opcode } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::FLine { opcode },
                        pc: self.core.ppc,
                    });
                }
                CycleBatchExit::TrapInstruction { trap_num } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::Trap { trap_num },
                        pc: self.core.ppc,
                    });
                }
                CycleBatchExit::Breakpoint { bp_num } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::Breakpoint { bp_num },
                        pc: self.core.ppc,
                    });
                }
                CycleBatchExit::IllegalInstruction { opcode } => {
                    return StopReason::Trap(TrapInfo {
                        kind: TrapKind::Illegal { opcode },
                        pc: self.core.ppc,
                    });
                }
            }
        }
    }
}

impl Cpu for M68kCpu {
    type Memory = FlatMemory;

    fn step(&mut self, mem: &mut Self::Memory) -> StopReason {
        // Publish the PC about to execute into the sanitizer shadow map
        // (a no-op when no shadow map is installed) -- see
        // `crate::sanitize::ShadowMap::set_current_pc`'s doc for why
        // this is the run loop's job: this is the one place that knows
        // "this PC is about to execute" *before* the instruction (and
        // any host-side library call it traps into) makes its memory
        // accesses, so every violation from here until the next step
        // is attributed to it.
        if let Some(shadow) = mem.shadow_mut() {
            shadow.set_current_pc(self.pc());
        }
        let op = self.sanitize_before_instruction(mem, self.pc());
        let result = self.core.step(mem);
        self.sanitize_after_instruction(mem, op);
        match result {
            StepResult::Ok { .. } => StopReason::Step,
            StepResult::Stopped => StopReason::Halted,
            StepResult::AlineTrap { opcode } => StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode },
                pc: self.core.ppc,
            }),
            StepResult::FlineTrap { opcode } => StopReason::Trap(TrapInfo {
                kind: TrapKind::FLine { opcode },
                pc: self.core.ppc,
            }),
            StepResult::TrapInstruction { trap_num } => StopReason::Trap(TrapInfo {
                kind: TrapKind::Trap { trap_num },
                pc: self.core.ppc,
            }),
            StepResult::Breakpoint { bp_num } => StopReason::Trap(TrapInfo {
                kind: TrapKind::Breakpoint { bp_num },
                pc: self.core.ppc,
            }),
            StepResult::IllegalInstruction { opcode } => StopReason::Trap(TrapInfo {
                kind: TrapKind::Illegal { opcode },
                pc: self.core.ppc,
            }),
        }
    }

    /// Runs via [`m68k::CpuCore::run_batch`] rather than stepping one
    /// instruction at a time through [`Cpu::step`]/`core.step` -- every
    /// trap/halt this runtime cares about is still surfaced at exactly
    /// the same boundary the old per-instruction loop stopped at (see
    /// [`m68k::BatchExit`]'s doc comment: traps are reported, never
    /// taken as hardware exceptions, matching [`StepResult`]
    /// one-for-one).
    ///
    /// The batch size is the only difference [`Self::jit`] makes here:
    /// when set, `max_instructions` is unbounded (`u32::MAX`), letting
    /// the crate's trace JIT compile hot backward-branch loops; when
    /// unset, it's `1`, so this still executes and reports one
    /// instruction at a time (preserving `--no-jit`'s per-instruction
    /// granularity as a correctness reference against `--jit`) while
    /// still getting `run_batch`'s other, independent speedup: it runs
    /// with `precise_bus` off and raw-pointer `fast_mem` access, unlike
    /// `core.step`, which always tracks cycle-accurate bus/fetch-cache
    /// state that this non-cycle-accurate runtime never uses. A
    /// `BudgetExhausted` exit (the batch ending without a trap/halt --
    /// always, in `--no-jit` mode's batch-of-1) just resumes the batch
    /// loop rather than returning early.
    fn run(&mut self, mem: &mut Self::Memory) -> StopReason {
        self.switch_phase();
        let reason = self.run_batches(mem);
        // An instruction noted for profiling that the loop stopped before
        // running (a trap) must not be charged on the next run, from
        // whatever state the host leaves.
        self.profile_pending = None;
        self.publish();
        self.switch_phase();
        reason
    }

    /// Runs [`Cpu::run`]'s loop with the watch active (see
    /// [`Self::limited_batch`]), one instruction per batch, so a debugged
    /// guest executes through the same calls into the `m68k` crate as
    /// under `--no-jit`. The JIT is disabled meanwhile.
    ///
    /// It reuses `run`'s loop instead of a second loop around
    /// [`m68k::CpuCore::run_batch`] or [`Cpu::step`] for two reasons.
    /// `step` emulates differently: it models the 68000/68010 prefetch,
    /// which `run_batch` does not, so a guest could behave differently
    /// under the debugger. And `run`'s speed depends on the compiler
    /// inlining `run_batch` and its callees into this one loop, which it
    /// does only while they have a single caller: a second `run_batch`
    /// call site, even with a separate bus type, slowed every ordinary
    /// `--no-jit` run by 9% to 19%.
    fn run_watched(
        &mut self,
        mem: &mut Self::Memory,
        watch_pcs: &[u32],
        budget: &mut u64,
        start: crate::cpu::WatchStart,
    ) -> StopReason {
        use crate::cpu::WatchStart;
        if *budget == 0 {
            // Nothing runs, but a watched start address is still
            // reported.
            let pc = self.core.pc;
            return if start != WatchStart::Resume && watch_pcs.contains(&pc) {
                StopReason::WatchedPc { pc }
            } else {
                StopReason::BudgetExhausted
            };
        }
        self.watch.pcs.clear();
        self.watch.pcs.extend_from_slice(watch_pcs);
        if !self.watch.pcs.is_sorted() {
            self.watch.pcs.sort_unstable();
        }
        self.watch.budget = *budget;
        self.watch.completed = start == WatchStart::AfterTrap;
        self.watch.compare = start != WatchStart::Resume;
        self.watch.new_site = mem.shadow().map(crate::sanitize::ShadowMap::new_site_flag);
        self.watch.active = true;
        self.refresh_limited();
        let stop = self.run(mem);
        self.watch.active = false;
        self.refresh_limited();
        *budget = self.watch.budget;
        stop
    }

    fn enable_profile(&mut self, sample_period: Option<u64>) {
        let mut profiler = crate::profile::Profiler::new(self.core.pc);
        if let Some(period) = sample_period {
            profiler.enable_sampling(period);
        }
        self.profiler = Some(Box::new(profiler));
        self.profile_pending = None;
        self.refresh_limited();
    }

    fn take_profile(&mut self) -> Option<crate::profile::Profiler> {
        // The last instruction is charged here: nothing runs after it.
        self.profile_flush(None);
        let mut profiler = self.profiler.take()?;
        self.refresh_limited();
        profiler.finish();
        Some(*profiler)
    }

    fn data_register(&self, reg: DataRegister) -> u32 {
        self.core.d(reg.0 as usize)
    }

    fn set_data_register(&mut self, reg: DataRegister, value: u32) {
        self.core.set_d(reg.0 as usize, value);
    }

    fn address_register(&self, reg: AddressRegister) -> u32 {
        self.core.a(reg.0 as usize)
    }

    fn cpu_type(&self) -> CpuType {
        self.core.cpu_type
    }

    fn has_fpu(&self) -> bool {
        self.core.fpu_present
            && !matches!(self.core.cpu_type, CpuType::M68EC040 | CpuType::M68LC040)
    }

    fn fpsp_emulate(&self) -> bool {
        if self.core.cpu_type == CpuType::M68060 {
            self.core.emulate_unimplemented_060
        } else {
            self.core.emulate_unimplemented_040
        }
    }

    fn fpsp_data(&self) -> bool {
        if self.core.cpu_type == CpuType::M68060 {
            self.core.emulate_data_traps_060
        } else {
            self.core.emulate_data_traps_040
        }
    }

    fn set_address_register(&mut self, reg: AddressRegister, value: u32) {
        self.core.set_a(reg.0 as usize, value);
    }

    fn pc(&self) -> u32 {
        self.core.pc
    }

    fn set_pc(&mut self, value: u32) {
        self.core.pc = value;
        // The prefetch queue may hold words fetched relative to the old
        // PC; drop them so the next `step` refetches from the new PC.
        self.core.invalidate_prefetch();
    }

    fn sr(&self) -> u16 {
        self.core.get_sr()
    }

    fn fpiar(&self) -> u32 {
        self.core.fpiar
    }

    fn fpu_state(&self) -> Option<crate::cpu::FpuState> {
        let mut fp = [(0u16, 0u64); 8];
        for (slot, reg) in fp.iter_mut().zip(self.core.fpr.iter()) {
            *slot = (reg.sign_exp, reg.mantissa);
        }
        Some(crate::cpu::FpuState {
            fp,
            fpcr: self.core.fpcr,
            fpsr: self.core.fpsr,
            fpiar: self.core.fpiar,
        })
    }

    fn set_fpu_state(&mut self, state: &crate::cpu::FpuState) {
        for (reg, &(sign_exp, mantissa)) in self.core.fpr.iter_mut().zip(state.fp.iter()) {
            reg.sign_exp = sign_exp;
            reg.mantissa = mantissa;
        }
        self.core.fpcr = state.fpcr;
        self.core.fpsr = state.fpsr;
        self.core.fpiar = state.fpiar;
    }

    /// Mirrors `CACRF_EnableI`/`CACRF_EnableD` onto the 68060's `EIC`/
    /// `EDC`, the two bits the real 68060.library's `CacheControl()` patch
    /// edits (its mask is `$80008000`; see the disassembly note in
    /// [`M68kCpu::with_config`]). `EBC`/`ESB` are untouched, as there.
    /// Other models keep no CACR image here.
    fn note_cache_control(&mut self, exec_bits: u32) {
        use m68k::core::cpu::{CACR_060_EDC, CACR_060_EIC};
        if self.core.cpu_type != CpuType::M68060 {
            return;
        }
        const CACRF_ENABLE_I: u32 = 1 << 0;
        const CACRF_ENABLE_D: u32 = 1 << 8;
        for (exec_bit, cacr_bit) in [
            (CACRF_ENABLE_I, CACR_060_EIC),
            (CACRF_ENABLE_D, CACR_060_EDC),
        ] {
            if exec_bits & exec_bit != 0 {
                self.core.cacr |= cacr_bit;
            } else {
                self.core.cacr &= !cacr_bit;
            }
        }
    }

    fn set_sr(&mut self, value: u16) {
        self.core.set_sr(value);
    }

    fn take_hardware_exception(&mut self, mem: &mut Self::Memory, kind: TrapKind) -> bool {
        use m68k::core::exceptions::vector;

        let vec_num = match kind {
            TrapKind::ALine { .. } => {
                debug_assert!(
                    false,
                    "ALine traps are never routed through take_hardware_exception"
                );
                return false;
            }
            TrapKind::FLine { .. } => vector::LINE_1111,
            TrapKind::Illegal { .. } | TrapKind::Breakpoint { .. } => vector::ILLEGAL_INSTRUCTION,
            TrapKind::Trap { trap_num } => vector::TRAP_BASE + u32::from(trap_num),
        };

        // A `0` entry means the guest never installed a handler for this
        // vector; jumping there would just run off into whatever
        // (probably zeroed) memory sits at address 0, so decline instead
        // -- see this method's doc comment on `crate::cpu::Cpu`. The table
        // is wherever `VBR` points: `68040.library` and `68060.library`
        // each point it at a scratch table on their stack to catch the
        // illegal `MOVEC` of a CPU probe, so reading absolute `vec_num * 4`
        // found no handler and the exception, which the CPU core takes
        // through `VBR` correctly, was reported as an unexpected stop.
        let handler = AddressSpace::read_u32(mem, self.core.vbr.wrapping_add(vec_num * 4));
        if handler == 0 {
            return false;
        }

        match kind {
            TrapKind::FLine { .. } => {
                self.core.take_fline_exception(mem);
            }
            TrapKind::Illegal { .. } => {
                self.core.take_illegal_exception(mem);
            }
            TrapKind::Breakpoint { .. } => {
                self.core.take_bkpt_exception(mem);
            }
            TrapKind::Trap { trap_num } => {
                self.core.take_trap_exception(mem, trap_num);
            }
            TrapKind::ALine { .. } => unreachable!("handled above"),
        }
        true
    }

    fn push_exception_frame(&mut self, mem: &mut Self::Memory, return_pc: u32) {
        let old_sr = self.core.get_sr();
        // Supervisor mode, on the supervisor stack, without trace: what
        // exception entry does before it writes the frame.
        self.core.set_sr((old_sr | 0x2000) & !0xC000);
        let top = self.address_register(AddressRegister(7));
        let size = if self.core.cpu_type == CpuType::M68000 {
            6
        } else {
            8
        };
        let sp = top.wrapping_sub(size);
        self.set_address_register(AddressRegister(7), sp);
        // Not published to the sanitizer: the frame is on the supervisor
        // stack, which is not the one it tracks (issue #422).
        AddressSpace::write_u16(mem, sp, old_sr);
        AddressSpace::write_u32(mem, sp.wrapping_add(2), return_pc);
        if size == 8 {
            AddressSpace::write_u16(mem, sp.wrapping_add(6), 0x0020);
        }
    }

    fn emulated_cycles(&self) -> u64 {
        // The idle time skipped while every task waited is emulated time
        // too ([`crate::runclock`]).
        self.cycles.saturating_add(self.clock.idle_cycles())
    }

    fn emulated_instructions(&self) -> u64 {
        self.instructions
    }

    fn set_run_limits(&mut self, limits: crate::cpu::RunLimits) {
        // Whatever ran under the old limits is theirs.
        self.publish();
        self.limits = limits.active().then_some(limits);
        self.refresh_limited();
    }

    fn set_preempt_deadline(&mut self, deadline: Option<std::time::Instant>) {
        if self.preempt_deadline != deadline {
            // Check the new deadline at the first batch, not after
            // whatever allowance the old one left.
            self.allowance = 0;
        }
        self.preempt_deadline = deadline;
        self.refresh_limited();
    }

    fn clock_hz(&self) -> Option<f64> {
        self.clock_hz
    }

    fn run_clock(&self) -> crate::runclock::RunClock {
        self.clock.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::WatchStart;
    use crate::sanitize::AccessSite;

    /// Loads `words` (big-endian opcode/operand words) into `mem` starting
    /// at `addr`.
    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    /// A fresh CPU with its PC set just past the reserved trap table, and
    /// A7 set to the top of memory.
    /// Guest memory for the tests below, big enough to hold the
    /// reserved trap-table region plus room for code and data above it.
    /// Derived from [`TRAP_TABLE_END`] rather than written as a literal:
    /// the region has grown nine times as libraries were added (see
    /// `TRAP_TABLE_SIZE`'s doc), and a hardcoded size silently becomes
    /// *smaller* than the region, at which point every test here
    /// executes past the end of memory and fails for a reason that has
    /// nothing to do with what it is testing. Found when
    /// `expansion.library`'s chunk pushed the region past `0x3000`.
    const TEST_MEM_SIZE: usize = TRAP_TABLE_END as usize + 0x2000;

    fn new_cpu_with_memory(size: usize) -> (M68kCpu, FlatMemory) {
        let mem = FlatMemory::new(size);
        let mut cpu = M68kCpu::new();
        cpu.set_pc(TRAP_TABLE_END);
        cpu.set_address_register(AddressRegister(7), size as u32);
        (cpu, mem)
    }

    #[test]
    fn fast_mem_returns_none_once_the_sanitizer_is_enabled() {
        // The single most important correctness detail in the sanitizer
        // feature: fast_mem must stop handing out a raw pointer once a
        // shadow map is installed, or the JIT's fast path would bypass
        // every check -- see AddressBus::fast_mem's doc comment on
        // FlatMemory.
        let mut mem = FlatMemory::new(0x100);
        assert!(AddressBus::fast_mem(&mut mem).is_some());

        mem.enable_sanitizer();

        assert!(AddressBus::fast_mem(&mut mem).is_none());
    }

    /// The base of the `i`th extra segment of [`memory_with_extra_segments`].
    fn segment_base(i: u32) -> u32 {
        0x1000_0000 + i * 0x100_0000
    }

    /// Chip RAM plus one Zorro III segment of `n * REGION_GRANULE` bytes for
    /// each of `sizes`, 16 MiB apart so that no two merge.
    fn memory_with_extra_segments(sizes: &[u32]) -> FlatMemory {
        use crate::memmap::{MemoryLayout, MemoryRegion, REGION_GRANULE, RegionKind};
        let mut regions = vec![MemoryRegion::new(RegionKind::Chip, 0, 0x10_0000)];
        for (i, &n) in (0u32..).zip(sizes) {
            regions.push(MemoryRegion::new(
                RegionKind::Zorro3,
                segment_base(i),
                n * REGION_GRANULE,
            ));
        }
        let mut mem = FlatMemory::from_layout(&MemoryLayout::new(regions).unwrap());
        for i in 0..sizes.len() as u32 {
            AddressSpace::write_u8(&mut mem, segment_base(i), i as u8);
        }
        mem
    }

    /// The windows as `(index of the segment, size)`, checking that each
    /// pointer is that segment's memory.
    fn windows(mem: &mut FlatMemory) -> Vec<(u32, u32)> {
        AddressBus::fast_mem_regions(mem)
            .iter()
            .flatten()
            .map(|r| {
                let i = (r.base - segment_base(0)) / 0x100_0000;
                assert_eq!(r.base, segment_base(i));
                // SAFETY: the pointer is the segment's memory, which `mem` owns.
                assert_eq!(unsafe { *r.ptr }, i as u8, "pointer of segment {i}");
                (i, r.len / crate::memmap::REGION_GRANULE)
            })
            .collect()
    }

    #[test]
    fn fast_mem_regions_are_the_extra_segments_largest_first() {
        let mut mem = memory_with_extra_segments(&[2, 5, 1]);
        assert_eq!(windows(&mut mem), [(1, 5), (0, 2), (2, 1)]);

        // Equal sizes keep their address order.
        let mut mem = memory_with_extra_segments(&[3, 5, 3, 5]);
        assert_eq!(windows(&mut mem), [(1, 5), (3, 5), (0, 3), (2, 3)]);

        // As many segments as windows.
        let mut mem = memory_with_extra_segments(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            windows(&mut mem),
            [
                (7, 8),
                (6, 7),
                (5, 6),
                (4, 5),
                (3, 4),
                (2, 3),
                (1, 2),
                (0, 1)
            ]
        );

        // More segments than windows: the smallest go without.
        let mut mem = memory_with_extra_segments(&[3, 10, 1, 7, 4, 9, 2, 8, 5, 6]);
        assert_eq!(
            windows(&mut mem),
            [
                (1, 10),
                (5, 9),
                (7, 8),
                (3, 7),
                (9, 6),
                (8, 5),
                (4, 4),
                (0, 3)
            ]
        );
    }

    /// A sanitized memory with both guest-access detectors on, for the
    /// bus-path tests below (issues #71/#72).
    fn access_checked_memory() -> FlatMemory {
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        mem.enable_sanitizer();
        let shadow = mem.shadow_mut().unwrap();
        shadow.report_low_memory = true;
        shadow.report_wild = true;
        mem
    }

    #[test]
    fn only_the_guest_cpus_bus_accesses_are_checked_for_low_memory_and_wild_pointers() {
        // The distinction the whole feature rests on: the CPU reaches
        // memory through the AddressBus impl, a native library handler
        // through AddressSpace. Handlers write ExecBase, library bases and
        // the vector slots constantly and must never be reported.
        let mut mem = access_checked_memory();
        let wild = (TEST_MEM_SIZE as u32) + 0x1000;

        // The handler path: silent, and still total.
        AddressSpace::write_u32(&mut mem, 0x2C, 0xDEAD_BEEF);
        assert_eq!(AddressSpace::read_u32(&mem, 0x2C), 0xDEAD_BEEF);
        AddressSpace::write_u32(&mut mem, 0, 1);
        assert_eq!(AddressSpace::read_u32(&mem, wild), 0);
        AddressSpace::write_u32(&mut mem, wild, 7);
        assert_eq!(mem.shadow().unwrap().violation_count(), 0);

        // The CPU's own data accesses: reported.
        AddressBus::write_long(&mut mem, 0, 2);
        AddressBus::read_long(&mut mem, 0x10);
        AddressBus::read_byte(&mut mem, wild);
        AddressBus::write_word(&mut mem, wild, 1);
        assert_eq!(mem.shadow().unwrap().violation_count(), 4);
    }

    #[test]
    fn instruction_fetches_and_peeks_are_never_guest_data_accesses() {
        let mut mem = access_checked_memory();
        let wild = (TEST_MEM_SIZE as u32) + 0x1000;
        // Opcode and extension-word fetches (a JSR into a jump table, an
        // A-line stub in low memory) go through read_immediate_*.
        AddressBus::read_immediate_word(&mut mem, 0xC4);
        AddressBus::read_immediate_long(&mut mem, 0x2CC);
        AddressBus::read_immediate_word(&mut mem, wild);
        // The sanitizer's own look at memory.
        mem.peek_u16(0x10);
        mem.peek_u32(0x20);
        assert_eq!(mem.shadow().unwrap().violation_count(), 0);
    }

    #[test]
    fn a_store_a_port_claims_is_not_a_wild_write() {
        // --uae-debug / --emu68-debug put their hooks at addresses no RAM
        // backs; a deliberate store to one is not a wild pointer.
        struct DebugPort;
        impl crate::memory::StorePort for DebugPort {
            fn claims(&self, addr: u32) -> bool {
                addr == 0xBF_FF00
            }
            fn store(&mut self, _: &dyn AddressSpace, _: u32, _: u32, _: crate::memory::StoreSize) {
            }
        }
        let mut mem = access_checked_memory();
        mem.add_store_port(Box::new(DebugPort));
        AddressBus::write_byte(&mut mem, 0xBF_FF00, b'x');
        assert_eq!(mem.shadow().unwrap().violation_count(), 0);
        // The same store one byte over is nobody's, so it is reported.
        AddressBus::write_byte(&mut mem, 0xBF_FF01, b'x');
        assert_eq!(mem.shadow().unwrap().violation_count(), 1);
    }

    #[test]
    fn a_movem_dummy_read_past_the_end_of_ram_is_not_a_wild_read() {
        // A 68000 MOVEM <ea>,<list> reads one word past its last
        // register and discards it; at the top of a RAM region that is
        // past the end. 4 registers from (end - 16) end exactly there.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        mem.enable_sanitizer();
        mem.shadow_mut().unwrap().report_wild = true;
        let start = cpu.pc();
        load_words(&mut mem, start, &[0x4CD8, 0x000F]); // movem.l (a0)+,d0-d3
        cpu.set_address_register(AddressRegister(0), (TEST_MEM_SIZE - 16) as u32);
        cpu.step(&mut mem);
        assert_eq!(
            mem.shadow().unwrap().violation_count(),
            0,
            "{:?}",
            mem.shadow().unwrap().violations()
        );
    }

    #[test]
    fn a_hardware_exception_vector_fetch_is_not_reported() {
        // The crate reads a vector with an ordinary read_long, right
        // after calling ipl_release_sample; the bus impl turns that into
        // "the next read is the CPU's".
        let mut mem = access_checked_memory();
        AddressBus::ipl_release_sample(&mut mem);
        AddressBus::read_long(&mut mem, 0x2C);
        assert_eq!(mem.shadow().unwrap().violation_count(), 0);
        AddressBus::read_long(&mut mem, 0x2C);
        assert_eq!(mem.shadow().unwrap().violation_count(), 1);
    }

    #[test]
    fn an_executed_null_store_and_wild_load_are_reported_with_the_guests_pc() {
        // End to end through the CPU: move.w d0,($0).w ; move.l (a0),d1
        // with a0 pointing nowhere.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let shadow = {
            mem.enable_sanitizer();
            mem.shadow_mut().unwrap()
        };
        shadow.report_low_memory = true;
        shadow.report_wild = true;
        let start = cpu.pc();
        load_words(&mut mem, start, &[0x31C0, 0x0000, 0x2210]);
        cpu.set_address_register(AddressRegister(0), 0xAAAA_4444);

        cpu.step(&mut mem);
        cpu.step(&mut mem);

        let v = mem.shadow().unwrap().violations();
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!((v[0].addr, v[0].pc), (0, start));
        assert_eq!(v[0].site, Some(AccessSite::NullPointer));
        assert_eq!(
            (v[1].pc, v[1].site),
            (start + 4, Some(AccessSite::Unmapped))
        );
    }

    #[test]
    fn clr_l_memory_destination_does_not_false_positive_an_uninit_read() {
        // Issue #222: a real 68000's CLR.L (A0) reads its destination
        // before writing zero, but that read must not be reported as an
        // uninitialized read once --sanitize-uninit (report_uninit) is
        // on, since the value is discarded and the byte is about to
        // become Valid anyway.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        // 0x4290: CLR.L (A0)
        load_words(&mut mem, start, &[0x4290]);
        let dest = 0x2000u32;
        cpu.set_address_register(AddressRegister(0), dest);

        mem.enable_sanitizer();
        mem.shadow_mut().unwrap().report_uninit = true;
        mem.shadow_mut().unwrap().mark_uninit(dest, 4);

        let reason = cpu.step(&mut mem);

        assert_eq!(reason, StopReason::Step);
        assert_eq!(
            mem.shadow().unwrap().violation_count(),
            0,
            "CLR's 68000 dummy read of Uninit memory must not be reported"
        );
        assert_eq!(mem.peek_u32(dest), 0, "CLR must still zero the destination");
    }

    #[test]
    fn clr_l_memory_destination_through_a_freed_pointer_still_reports() {
        // The exemption above is specifically for Uninit, not
        // Unaddressable: CLR through a genuinely bad pointer (e.g. a
        // use-after-free) is a real bug it must not hide.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_words(&mut mem, start, &[0x4290]); // CLR.L (A0)
        let dest = 0x2000u32;
        cpu.set_address_register(AddressRegister(0), dest);

        mem.enable_sanitizer();
        mem.shadow_mut()
            .unwrap()
            .mark_unaddressable(dest, 4, crate::sanitize::PoisonReason::Freed);

        cpu.step(&mut mem);

        let shadow = mem.shadow().unwrap();
        // Exactly one violation describes the dummy read; the M68000's
        // 16-bit data bus also splits the long write into two word
        // cycles at different addresses (`splits_long_stores`), each
        // its own InvalidWrite entry -- immaterial here, this test only
        // cares that the read is not excused.
        assert!(
            shadow
                .violations()
                .iter()
                .any(|v| v.kind == crate::sanitize::ViolationKind::InvalidRead
                    && v.reason == Some(crate::sanitize::PoisonReason::Freed)),
            "CLR through a freed pointer must still report its read: {:#?}",
            shadow.violations()
        );
    }

    /// Runs `movem.l (a0)+,d0-d1` on a 68000 over 8 bytes at 0x2000 that
    /// `prepare` marks, and returns the violations it reports.
    fn movem_restore_violations(
        prepare: impl FnOnce(&mut crate::sanitize::ShadowMap),
    ) -> Vec<crate::sanitize::Violation> {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        // 0x4CD8 0x0003: MOVEM.L (A0)+,D0-D1
        load_words(&mut mem, start, &[0x4CD8, 0x0003]);
        cpu.set_address_register(AddressRegister(0), 0x2000);
        mem.write_u32(0x2000, 0x1122_3344);
        mem.write_u32(0x2004, 0x5566_7788);

        mem.enable_sanitizer();
        let shadow = mem.shadow_mut().unwrap();
        shadow.report_uninit = true;
        prepare(shadow);

        assert_eq!(cpu.step(&mut mem), StopReason::Step);
        assert_eq!(cpu.data_register(DataRegister(1)), 0x5566_7788);
        mem.shadow().unwrap().violations().to_vec()
    }

    #[test]
    fn movem_dummy_read_of_uninit_memory_is_not_reported() {
        // The word after the last register is the 68000's discarded
        // dummy read: an Uninit word there is not a bug.
        let violations = movem_restore_violations(|s| s.mark_uninit(0x2008, 2));
        assert!(violations.is_empty(), "{violations:#?}");
    }

    #[test]
    fn movem_register_load_of_uninit_memory_still_reports() {
        // Only the dummy word is excused, not the registers' own loads.
        let violations = movem_restore_violations(|s| s.mark_uninit(0x2004, 2));
        assert!(
            violations
                .iter()
                .any(|v| v.kind == crate::sanitize::ViolationKind::UninitRead),
            "{violations:#?}"
        );
    }

    #[test]
    fn movem_dummy_read_of_freed_memory_still_reports() {
        let violations = movem_restore_violations(|s| {
            s.mark_unaddressable(0x2008, 2, crate::sanitize::PoisonReason::Freed)
        });
        assert!(
            violations
                .iter()
                .any(|v| v.kind == crate::sanitize::ViolationKind::InvalidRead),
            "{violations:#?}"
        );
    }

    #[test]
    fn moveq_sets_data_register_and_advances_pc() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        // 0x7005: MOVEQ.L #5, D0
        load_words(&mut mem, start, &[0x7005]);

        let reason = cpu.step(&mut mem);

        assert_eq!(reason, StopReason::Step);
        assert_eq!(cpu.data_register(DataRegister(0)), 5);
        assert_eq!(cpu.pc(), start + 2);
    }

    #[test]
    fn nop_advances_pc_without_changing_registers() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        // 0x4E71: NOP
        load_words(&mut mem, start, &[0x4E71]);
        cpu.set_data_register(DataRegister(1), 0xABCD_1234);

        let reason = cpu.step(&mut mem);

        assert_eq!(reason, StopReason::Step);
        assert_eq!(cpu.data_register(DataRegister(1)), 0xABCD_1234);
        assert_eq!(cpu.pc(), start + 2);
    }

    #[test]
    fn trap_instruction_surfaces_as_stop_reason_trap() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        // 0x4E40: TRAP #0
        load_words(&mut mem, start, &[0x4E40]);

        let reason = cpu.step(&mut mem);

        assert_eq!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::Trap { trap_num: 0 },
                pc: start,
            })
        );
        // The m68k core still advances PC past the trapping word even
        // though the trap is intercepted rather than taken as a hardware
        // exception.
        assert_eq!(cpu.pc(), start + 2);
    }

    #[test]
    fn with_config_pre_68020_traps_fline_regardless_of_fpu_present() {
        // A real coprocessor-ID-1 F-line opcode (the generic FPU
        // instruction word format); pre-68020 CPUs have no coprocessor
        // interface at all, so this always traps -- see
        // M68kCpu::with_config's doc comment.
        let mut cpu = M68kCpu::with_config(CpuType::M68000, true);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &[0xF200, 0x0000]);

        let reason = cpu.step(&mut mem);

        assert!(
            matches!(
                reason,
                StopReason::Trap(TrapInfo {
                    kind: TrapKind::FLine { .. },
                    ..
                })
            ),
            "expected an FLine trap, got {reason:?}"
        );
    }

    #[test]
    fn with_config_68020_with_no_fpu_traps_fline() {
        let mut cpu = M68kCpu::with_config(CpuType::M68020, false);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &[0xF200, 0x0000]);

        let reason = cpu.step(&mut mem);

        assert!(
            matches!(
                reason,
                StopReason::Trap(TrapInfo {
                    kind: TrapKind::FLine { .. },
                    ..
                })
            ),
            "expected an FLine trap (no FPU fitted), got {reason:?}"
        );
    }

    #[test]
    fn with_config_68020_with_fpu_does_not_trap_fline() {
        let mut cpu = M68kCpu::with_config(CpuType::M68020, true);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &[0xF200, 0x0000]);

        let reason = cpu.step(&mut mem);

        assert!(
            !matches!(
                reason,
                StopReason::Trap(TrapInfo {
                    kind: TrapKind::FLine { .. },
                    ..
                })
            ),
            "a fitted FPU should decode this as a real instruction, not trap: {reason:?}"
        );
    }

    // --- --fpsp (issue #129) ---
    //
    // MOVEP is one of the instructions a real 68060 removed from
    // silicon (see `M68kCpu::set_emulate_unimplemented_060`'s doc);
    // unlike the F-line/A-line traps this `backend` module routes
    // through `Cpu::take_hardware_exception` itself, the `m68k` crate
    // takes this one as a genuine CPU-level hardware exception directly
    // inside `step` (reading the real vector 61 -- `UNIMPLEMENTED_
    // INTEGER` -- from guest memory and jumping `PC` there), the same
    // way real silicon does. volamos never populates that vector table
    // slot (there is no `68060.library`/`SetPatch` here to do it), so
    // on a fresh `FlatMemory` it reads back `0` -- a deterministic,
    // distinctive "the exception was taken" signature these tests use
    // instead of decoding `m68k`'s own internal step-result variants.

    /// A `MOVEP.L (d16,A0), D0` opcode (mem-to-register, long): one of
    /// the instructions `trap_unimpl_060` traps for real 68060 fidelity
    /// -- see `m68k::core::decode`'s dispatch_group_0, which checks this
    /// *before* consuming the following displacement word, so it's
    /// enough to test standalone.
    const MOVEP_L_MEM_TO_D0: u16 = 0x0148;

    #[test]
    fn movep_traps_on_m68060_by_default() {
        // Default `emulate_unimplemented_060 = false` -- real-hardware
        // fidelity -- must make MOVEP take the real vector-61 hardware
        // exception instead of executing, exactly like real 68060
        // silicon.
        let mut cpu = M68kCpu::with_config(CpuType::M68060, false);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        cpu.set_address_register(AddressRegister(7), TEST_MEM_SIZE as u32);
        // Displacement word (0) immediately follows the opcode; MOVEP
        // traps before ever reading it, so its value doesn't matter.
        load_words(&mut mem, TRAP_TABLE_END, &[MOVEP_L_MEM_TO_D0, 0x0000]);
        cpu.set_data_register(DataRegister(0), 0xDEAD_BEEF);

        cpu.step(&mut mem);

        // `take_exception` jumps PC to whatever address vector 61 holds
        // in guest memory; volamos never installs a real handler there
        // (no SetPatch equivalent -- see issue #129), so a fresh,
        // zero-filled `FlatMemory` reads back exactly 0. That's the
        // real-hardware-exception signature this test is checking for
        // -- the opcode's own fallthrough PC would be
        // `TRAP_TABLE_END + 4`, never 0.
        assert_eq!(
            cpu.pc(),
            0,
            "expected the real vector-61 hardware exception to fire (PC jumped to the vector \
             table's -- empty -- contents), but MOVEP executed instead"
        );
        assert_eq!(
            cpu.data_register(DataRegister(0)),
            0xDEAD_BEEF,
            "D0 must be untouched -- the trap fires before MOVEP ever reads memory into it"
        );
    }

    #[test]
    fn movep_executes_natively_on_m68060_with_emulate_unimplemented_060() {
        // Opt-in `--fpsp`: the same instruction now executes
        // for real instead of trapping.
        let mut cpu = M68kCpu::with_config(CpuType::M68060, false);
        cpu.set_emulate_unimplemented_060(true);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        cpu.set_address_register(AddressRegister(7), TEST_MEM_SIZE as u32);
        let start = cpu.pc();
        load_words(&mut mem, start, &[MOVEP_L_MEM_TO_D0, 0x0000]);
        // A0 points at a scratch area well past the loaded opcode/
        // displacement words; MOVEP.L reads one byte each at a 2-byte
        // stride (addr, addr+2, addr+4, addr+6) into D0 -- i.e. just the
        // high byte of each 16-bit word written below (big-endian, see
        // FlatMemory::write_u16), not the whole word.
        let scratch = start + 0x100;
        cpu.set_address_register(AddressRegister(0), scratch);
        mem.write_u16(scratch, 0x1200);
        mem.write_u16(scratch + 2, 0x5600);
        mem.write_u16(scratch + 4, 0x9A00);
        mem.write_u16(scratch + 6, 0xDE00);

        cpu.step(&mut mem);

        assert_eq!(
            cpu.pc(),
            start + 4,
            "MOVEP should execute and advance PC past the opcode + displacement word, not trap"
        );
        assert_eq!(
            cpu.data_register(DataRegister(0)),
            0x1256_9ADE,
            "MOVEP.L should have assembled D0 from the high byte of each word at the 2-byte \
             stride"
        );
    }

    // --- --fpsp, extended to --cpu 68040 (issue #217) ---
    //
    // FINT is one of the opmodes `trap_unimpl_040` traps for real 68040
    // fidelity -- unlike MOVEP above, this is a genuine F-line
    // instruction the `m68k` crate decodes and dispatches internally
    // (`exec_fpu_op0`), which on the trapping path takes the real
    // vector-11 (`LINE_1111`) hardware exception directly inside
    // `step` -- the same "jumps PC to whatever's in the vector table,
    // which is zero on a fresh FlatMemory" signature the MOVEP tests
    // above use for vector 61.

    /// `FINT FP0,FP1` (register-to-register form, opmode `0x01`): the
    /// 68040 drops FINT/FINTRZ from silicon (68040UM table 9-10) even
    /// though the 68060 keeps them native -- the two models' trap sets
    /// genuinely differ, not just a subset relationship, which is why
    /// `fpu_040_traps_opmode` can't just reuse `fpu_060_traps_opmode`
    /// wholesale (see `M68kCpu::set_emulate_unimplemented_040`'s doc).
    const FINT_FP0_TO_FP1: [u16; 2] = [0xF200, 0x0081];

    #[test]
    fn fint_executes_natively_on_bare_m68040_with_config() {
        // The `m68k` crate's own default for `emulate_unimplemented_040`
        // is `true` (native execution) -- the *opposite* polarity from
        // `emulate_unimplemented_060`'s `false` default -- kept that
        // way upstream for its own backward compatibility. `with_config`
        // alone, with no `set_emulate_unimplemented_040` call, inherits
        // that crate default as-is: this test locks that in, precisely
        // because it's the surprising case that makes the unconditional
        // `cpu.set_emulate_unimplemented_040(fpsp_emulate)` call in
        // `main.rs` necessary (not just an override, the way the 060
        // equivalent is) -- see that method's doc.
        let mut cpu = M68kCpu::with_config(CpuType::M68040, true);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        cpu.set_address_register(AddressRegister(7), TEST_MEM_SIZE as u32);
        load_words(&mut mem, TRAP_TABLE_END, &FINT_FP0_TO_FP1);

        cpu.step(&mut mem);

        assert_eq!(
            cpu.pc(),
            TRAP_TABLE_END + 4,
            "FINT should execute and advance PC past the opcode + extension word, not trap, \
             matching the m68k crate's own default"
        );
    }

    #[test]
    fn fint_traps_on_m68040_with_emulate_unimplemented_040_false() {
        // volamos's own real-hardware-faithful default, set explicitly
        // by `main.rs` on every `--cpu 68040` run (see
        // `M68kCpu::set_emulate_unimplemented_040`'s doc for why this
        // can't be left at the crate's own default).
        let mut cpu = M68kCpu::with_config(CpuType::M68040, true);
        cpu.set_emulate_unimplemented_040(false);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        cpu.set_address_register(AddressRegister(7), TEST_MEM_SIZE as u32);
        load_words(&mut mem, TRAP_TABLE_END, &FINT_FP0_TO_FP1);

        cpu.step(&mut mem);

        // `jump_vector` sets PC to whatever vector 11's slot holds in
        // guest memory; a fresh, zero-filled `FlatMemory` reads back
        // exactly 0 there -- the real-hardware-exception signature, the
        // same one the MOVEP/vector-61 tests above use.
        assert_eq!(
            cpu.pc(),
            0,
            "expected the real vector-11 hardware exception to fire (PC jumped to the vector \
             table's -- empty -- contents), but FINT executed instead"
        );
    }

    #[test]
    fn fint_executes_natively_on_m68040_with_emulate_unimplemented_040_true() {
        // Opt-in `--fpsp`: the same instruction now executes
        // for real instead of trapping.
        let mut cpu = M68kCpu::with_config(CpuType::M68040, true);
        cpu.set_emulate_unimplemented_040(true);
        cpu.set_pc(TRAP_TABLE_END);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        cpu.set_address_register(AddressRegister(7), TEST_MEM_SIZE as u32);
        load_words(&mut mem, TRAP_TABLE_END, &FINT_FP0_TO_FP1);

        cpu.step(&mut mem);

        assert_eq!(
            cpu.pc(),
            TRAP_TABLE_END + 4,
            "FINT should execute and advance PC past the opcode + extension word, not trap"
        );
    }

    #[test]
    fn aline_opcode_surfaces_as_stop_reason_trap_with_pc_of_trapping_instruction() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        // 0x7007: MOVEQ.L #7, D0 (step 1, just to move PC off the reset value)
        // 0xA000: A-line trap opcode (library jump-table style vector)
        let start = cpu.pc();
        load_words(&mut mem, start, &[0x7007, 0xA000]);

        let first = cpu.step(&mut mem);
        assert_eq!(first, StopReason::Step);
        let aline_pc = cpu.pc();

        let reason = cpu.step(&mut mem);

        assert_eq!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                pc: aline_pc,
            })
        );
        assert_eq!(cpu.pc(), aline_pc + 2);
    }

    #[test]
    fn address_register_roundtrip() {
        let (mut cpu, _mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_address_register(AddressRegister(3), 0xDEAD_BEEF);
        assert_eq!(cpu.address_register(AddressRegister(3)), 0xDEAD_BEEF);
    }

    #[test]
    fn status_register_roundtrip() {
        let (mut cpu, _mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_sr(0x2700);
        assert_eq!(cpu.sr(), 0x2700);
    }

    #[test]
    fn run_reports_pc_out_of_bounds_instead_of_silently_reading_zeros_forever() {
        // A JSR/JMP through a bad address register (e.g. a guest bug --
        // found via the real PhxAss assembler jumping through an
        // uninitialized/garbage value) can send PC to a wildly
        // out-of-range address. Without an eager bounds check,
        // AddressSpace's "out-of-range reads are 0" convention means the
        // CPU would decode an endless stream of zero-word instructions,
        // walk forward (with u32 wraparound) potentially forever, and
        // only stop if it happened to wrap back around onto something
        // that traps -- reporting a misleading address far from the real
        // bug. `Cpu::run` must catch this immediately instead.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_pc(0xFFFF_FFD1);

        let reason = cpu.run(&mut mem);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: 0xFFFF_FFD1 });
    }

    #[test]
    fn jit_mode_also_reports_pc_out_of_bounds() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_jit(true);
        cpu.set_pc(0xFFFF_FFD1);

        let reason = cpu.run(&mut mem);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: 0xFFFF_FFD1 });
    }

    /// Three `MOVEQ`s into D0-D2, then an A-line trap.
    fn load_three_moveqs(mem: &mut FlatMemory, start: u32) {
        load_words(
            mem,
            start,
            &[
                0x7001, // MOVEQ #1, D0
                0x7202, // MOVEQ #2, D1
                0x7403, // MOVEQ #3, D2
                0xA000, // A-line trap
            ],
        );
    }

    #[test]
    fn run_watched_stops_before_a_watched_address_and_resumes_past_it() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        let watched = start + 4;
        let mut budget = u64::MAX;

        let reason = cpu.run_watched(&mut mem, &[watched], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::WatchedPc { pc: watched });
        assert_eq!(cpu.pc(), watched);
        assert_eq!(cpu.data_register(DataRegister(1)), 2);
        assert_eq!(
            cpu.data_register(DataRegister(2)),
            0,
            "the instruction at the watched address must not have executed"
        );

        // A fresh start there is a stop there again, with nothing run.
        let reason = cpu.run_watched(&mut mem, &[watched], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::WatchedPc { pc: watched });
        assert_eq!(cpu.data_register(DataRegister(2)), 0);

        // Resuming runs the instruction, on to the trap.
        let reason = cpu.run_watched(&mut mem, &[watched], &mut budget, WatchStart::Resume);

        assert_eq!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                pc: start + 6,
            })
        );
        assert_eq!(cpu.data_register(DataRegister(2)), 3);
    }

    #[test]
    fn run_watched_counts_retired_instructions_against_its_budget() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        let mut budget = 2;

        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::BudgetExhausted);
        assert_eq!(budget, 0);
        assert_eq!(cpu.pc(), start + 4);

        // With nothing left, nothing runs.
        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::BudgetExhausted);
        assert_eq!(cpu.pc(), start + 4);

        // A watched address it would start at is still what it reports,
        // unless it is to resume from it.
        let here = [start + 4];
        let reason = cpu.run_watched(&mut mem, &here, &mut budget, WatchStart::Fresh);
        assert_eq!(reason, StopReason::WatchedPc { pc: start + 4 });
        let reason = cpu.run_watched(&mut mem, &here, &mut budget, WatchStart::Resume);
        assert_eq!(reason, StopReason::BudgetExhausted);

        // The trapping instruction is not counted.
        budget = 5;
        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert!(matches!(reason, StopReason::Trap(_)), "{reason:?}");
        assert_eq!(budget, 4, "one MOVEQ retired, the A-line did not");
    }

    #[test]
    fn run_watched_reports_a_watched_address_reached_as_the_budget_ends() {
        // The next call would start at the watched address without
        // comparing it, so reporting the budget instead would lose the stop.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        let mut budget = 2;

        let reason = cpu.run_watched(&mut mem, &[start + 4], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::WatchedPc { pc: start + 4 });
    }

    #[test]
    fn run_watched_stops_at_a_loop_head_on_every_pass_even_with_the_jit_on() {
        // Enough passes for the trace JIT to compile the loop, were it
        // allowed to: a watched run must stay on batches of one
        // instruction, or it would run past the address inside a trace.
        let passes = 5000u16;
        let words: &[u16] = &[
            0x303C,
            passes - 1, // MOVE.W #passes-1, D0
            0x4E71,     // [loop] NOP
            0x51C8,
            0xFFFC, // DBRA D0, loop (disp = -4)
            0xA000, // A-line trap: stop here
        ];
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, words);
        let mut cpu = M68kCpu::new();
        cpu.set_jit(true);
        cpu.set_pc(TRAP_TABLE_END);
        let loop_head = TRAP_TABLE_END + 4;
        let mut budget = u64::MAX;

        let mut stops = 0;
        let mut start = WatchStart::Fresh;
        loop {
            match cpu.run_watched(&mut mem, &[loop_head], &mut budget, start) {
                StopReason::WatchedPc { pc } => {
                    assert_eq!(pc, loop_head);
                    stops += 1;
                    start = WatchStart::Resume;
                }
                StopReason::Trap(_) => break,
                other => panic!("unexpected stop: {other:?}"),
            }
        }
        assert_eq!(stops, passes);

        // And an ordinary run afterwards is not watched any more.
        cpu.set_pc(TRAP_TABLE_END);
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
    }

    #[test]
    fn run_watched_after_a_trap_counts_it_and_compares_where_it_starts() {
        // The caller handled a trap and moved the program counter: that
        // address is compared before anything runs.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        let mut budget = 5;

        let reason = cpu.run_watched(&mut mem, &[start], &mut budget, WatchStart::AfterTrap);

        assert_eq!(reason, StopReason::WatchedPc { pc: start });
        assert_eq!(budget, 4, "the trapping instruction is counted now");
        assert_eq!(cpu.data_register(DataRegister(0)), 0, "nothing ran");

        // And the budget may end on it: nothing runs then either.
        let mut budget = 1;
        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::AfterTrap);

        assert_eq!(reason, StopReason::BudgetExhausted);
        assert_eq!(budget, 0);
        assert_eq!(cpu.pc(), start);
    }

    #[test]
    fn run_watched_takes_its_addresses_in_any_order() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        let watched = [start + 4, start + 6, start + 2];
        let mut budget = u64::MAX;

        for expected in [start + 2, start + 4, start + 6] {
            let reason = cpu.run_watched(&mut mem, &watched, &mut budget, WatchStart::Resume);
            assert_eq!(reason, StopReason::WatchedPc { pc: expected });
        }
    }

    #[test]
    fn run_watched_reports_pc_out_of_bounds_like_run() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_pc(0xFFFF_FFD1);
        let mut budget = u64::MAX;

        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: 0xFFFF_FFD1 });
    }

    #[test]
    fn run_watched_ends_a_step_over_a_wild_jump_before_reporting_the_address() {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        let wild = 0x00F0_0000;
        load_words(&mut mem, start, &[0x4EF9, 0x00F0, 0x0000]); // JMP $F00000
        let mut budget = 1;

        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::BudgetExhausted);
        assert_eq!(budget, 0);
        assert_eq!(cpu.pc(), wild);

        // Going on from there is the error.
        let mut budget = 1;
        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: wild });

        // And with budget to spare it is reported at once, watched or not:
        // there is no instruction there to stop before.
        cpu.set_pc(start);
        let mut budget = 5;
        let reason = cpu.run_watched(&mut mem, &[wild], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: wild });
        assert_eq!(budget, 4);

        // As `run` does, with a run limit reached on the same instruction.
        cpu.set_pc(start);
        cpu.set_run_limits(crate::cpu::RunLimits {
            max_instructions: Some(1),
            ..Default::default()
        });
        let mut budget = 5;
        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: wild });
    }

    #[test]
    fn run_watched_stops_on_the_cycle_counting_path_too() {
        // `--clock-mhz` runs cycle-budgeted batches: under a watch each is
        // cut to one instruction, and the cycles are still counted.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        cpu.set_clock_mhz(Some(7.09));
        let mut budget = u64::MAX;

        let reason = cpu.run_watched(&mut mem, &[start + 4], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::WatchedPc { pc: start + 4 });
        assert_eq!(cpu.data_register(DataRegister(2)), 0);
        assert!(cpu.emulated_cycles() > 0, "two MOVEQs take cycles");

        let mut budget = 1;
        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(reason, StopReason::BudgetExhausted);
        assert_eq!(cpu.pc(), start + 6);
    }

    /// The clocks that the instruction `opcode` takes, which accesses
    /// memory through A0, at `offset` into a cache line.
    fn clocks_at(cpu_type: CpuType, opcode: u16, offset: usize) -> u64 {
        let line = (TRAP_TABLE_END + 0x100) & !15;
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        let mut cpu = M68kCpu::with_config(cpu_type, false);
        load_words(&mut mem, TRAP_TABLE_END, &[opcode, 0xA000]);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.set_address_register(AddressRegister(0), line + offset as u32);
        cpu.set_clock_mhz(Some(25.0));
        cpu.run(&mut mem);
        cpu.emulated_cycles()
    }

    #[test]
    fn misaligned_accesses_take_extra_clocks() {
        const READ_WORD: u16 = 0x3010; // move.w (a0),d0
        const READ_LONG: u16 = 0x2010; // move.l (a0),d0
        const WRITE_WORD: u16 = 0x3080; // move.w d0,(a0)
        const WRITE_LONG: u16 = 0x2080; // move.l d0,(a0)

        // The extra clocks at each offset, repeated to the end of the line.
        let expected: [(CpuType, u16, &[u64]); 14] = [
            // The 68000 can't access odd addresses.
            (CpuType::M68000, READ_LONG, &[0]),
            (CpuType::M68000, WRITE_LONG, &[0]),
            (CpuType::M68020, READ_WORD, &[0, 0, 0, 3]),
            (CpuType::M68020, READ_LONG, &[0, 3, 3, 3]),
            (CpuType::M68020, WRITE_WORD, &[0, 0, 0, 3]),
            (CpuType::M68020, WRITE_LONG, &[0, 3, 3, 3]),
            (CpuType::M68030, READ_LONG, &[0, 2, 2, 2]),
            (CpuType::M68030, WRITE_LONG, &[0, 2, 2, 2]),
            (CpuType::M68040, READ_LONG, &[0, 0, 0, 0, 0, 1, 1, 1]),
            (
                CpuType::M68040,
                WRITE_LONG,
                &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1],
            ),
            (CpuType::M68060, READ_WORD, &[0, 0, 0, 1]),
            (CpuType::M68060, READ_LONG, &[0, 1, 1, 1]),
            (CpuType::M68060, WRITE_WORD, &[0, 0, 0, 2]),
            (CpuType::M68060, WRITE_LONG, &[0, 2, 2, 2]),
        ];
        for (cpu_type, opcode, extra) in expected {
            let aligned = clocks_at(cpu_type, opcode, 0);
            let step = if cpu_type == CpuType::M68000 { 2 } else { 1 };
            for offset in (0..16).step_by(step) {
                assert_eq!(
                    clocks_at(cpu_type, opcode, offset),
                    aligned + extra[offset % extra.len()],
                    "{cpu_type:?} {opcode:#06x} at {offset}"
                );
            }
        }
    }

    #[test]
    fn run_watched_honours_the_run_limits_too() {
        // `--max-instructions` covers a debugged run as it does any other.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        let start = cpu.pc();
        load_three_moveqs(&mut mem, start);
        cpu.set_run_limits(crate::cpu::RunLimits {
            max_instructions: Some(2),
            ..Default::default()
        });
        let mut budget = u64::MAX;

        let reason = cpu.run_watched(&mut mem, &[], &mut budget, WatchStart::Fresh);

        assert_eq!(
            reason,
            StopReason::LimitReached(crate::cpu::LimitKind::Instructions)
        );
        assert_eq!(cpu.pc(), start + 4);
    }

    #[test]
    fn jit_batch_execution_matches_interpreter_for_a_backward_branch_loop() {
        // A DBRA-based backward-branch loop -- deliberately chosen since
        // it's the specific pattern the trace JIT compiles (see
        // `M68kCpu::run`'s doc comment), so this exercises the actual
        // native-code path rather than just trap/budget plumbing. Both
        // modes must agree exactly: the interpreter is this runtime's
        // correctness reference (see the CLI's `--jit`/`--no-jit`
        // flags' doc), so any divergence here would be a real bug.
        let words: &[u16] = &[
            0x7004, // MOVEQ #4, D0
            0x4E71, // [loop] NOP
            0x51C8, 0xFFFC, // DBRA D0, loop (disp = -4)
            0xA000, // A-line trap: stop here
        ];

        let mut interp_mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut interp_mem, TRAP_TABLE_END, words);
        let mut interp_cpu = M68kCpu::new();
        interp_cpu.set_pc(TRAP_TABLE_END);
        let interp_reason = interp_cpu.run(&mut interp_mem);

        let mut jit_mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut jit_mem, TRAP_TABLE_END, words);
        let mut jit_cpu = M68kCpu::new();
        jit_cpu.set_jit(true);
        jit_cpu.set_pc(TRAP_TABLE_END);
        let jit_reason = jit_cpu.run(&mut jit_mem);

        assert_eq!(interp_reason, jit_reason);
        assert_eq!(
            interp_cpu.data_register(DataRegister(0)),
            jit_cpu.data_register(DataRegister(0)),
        );
        assert_eq!(interp_cpu.pc(), jit_cpu.pc());
    }

    /// Test (issue #332): RAM in an extra, non-contiguous segment is
    /// reachable from guest code on the interpreter and through the
    /// JIT's additional direct-memory window, with identical results,
    /// and an address in no segment reads 0 instead of faulting.
    #[test]
    fn extra_ram_segment_is_reachable_from_interpreter_and_jit_alike() {
        use crate::memmap::{MemoryLayout, MemoryRegion, RegionKind};
        const ACCEL: u32 = 0x0800_0000;
        let layout = MemoryLayout::new(vec![
            MemoryRegion::new(RegionKind::Chip, 0, 0x20_0000),
            MemoryRegion::new(RegionKind::Accelerator, ACCEL, 0x10_0000),
        ])
        .unwrap();
        let words: &[u16] = &[
            0x7004, // MOVEQ #4,D0
            0x23C0, 0x0800, 0x0000, // [loop] MOVE.L D0,($08000000).L
            0x2239, 0x0800, 0x0000, // MOVE.L ($08000000).L,D1
            0x51C8, 0xFFF2, // DBRA D0,loop
            0x2439, 0x5000, 0x0000, // MOVE.L ($50000000).L,D2 -- unmapped
            0xA000, // A-line trap: stop here
        ];

        let run = |jit: bool| {
            let mut mem = FlatMemory::from_layout(&layout);
            load_words(&mut mem, TRAP_TABLE_END, words);
            let mut cpu = M68kCpu::with_config(CpuType::M68020, false);
            cpu.set_jit(jit);
            cpu.set_pc(TRAP_TABLE_END);
            let reason = cpu.run(&mut mem);
            (
                reason,
                cpu.data_register(DataRegister(1)),
                cpu.data_register(DataRegister(2)),
                AddressSpace::read_u32(&mem, ACCEL),
            )
        };
        let interp = run(false);
        let jit = run(true);
        assert_eq!(interp, jit, "interpreter and JIT must agree");
        // The loop's last pass stores and reloads D0 = 0.
        assert_eq!((interp.1, interp.2, interp.3), (0, 0, 0));

        // A store the loop leaves behind proves the write landed: run
        // once with D0 = 4 as the final value instead.
        let mut mem = FlatMemory::from_layout(&layout);
        load_words(
            &mut mem,
            TRAP_TABLE_END,
            &[0x7007, 0x23C0, 0x0800, 0x0000, 0xA000],
        );
        let mut cpu = M68kCpu::with_config(CpuType::M68020, false);
        cpu.set_jit(true);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.run(&mut mem);
        assert_eq!(AddressSpace::read_u32(&mem, ACCEL), 7);
    }

    /// Issue #322, settled by the memory map (#332): addresses no RAM
    /// region covers -- the motherboard/CIA/RTC window, the custom-chip
    /// page, the ROM window (reads *and* writes) and everything above the
    /// highest region -- read 0 and drop writes at every access width,
    /// and a probe's write is not readable back. Measured on a real
    /// A1200 (Kickstart 3.1): the unpopulated parts of `$DA0000-$DEFFFF`
    /// read 0 and a pattern written there is not retained. (amitools
    /// #277, merged after vamos 0.8.1, returns all ones instead.)
    ///
    /// The accesses sit in a `DBRA` loop: the trace JIT only compiles
    /// backward-branch loops, so straight-line code would never leave the
    /// interpreter and the JIT leg would prove nothing.
    #[test]
    fn unmapped_device_and_rom_windows_read_zero_and_drop_writes() {
        use crate::memmap::MemoryLayout;
        let layout = MemoryLayout::default_for_address_bits(32);
        let body: Vec<u16> = vec![
            0x33FC, 0x1234, 0x00DB, 0x0000, // MOVE.W #$1234,($DB0000).L
            0x3039, 0x00DB, 0x0000, // MOVE.W ($DB0000).L,D0 -- write not retained
            0x1A39, 0x00DB, 0x0003, // MOVE.B ($DB0003).L,D5 -- byte access
            0x2239, 0x00F8, 0x0000, // MOVE.L ($F80000).L,D1 -- ROM window read
            0x23FC, 0xDEAD, 0xBEEF, 0x00F8, 0x0000, // MOVE.L #$DEADBEEF,($F80000).L
            0x2C39, 0x00F8, 0x0000, // MOVE.L ($F80000).L,D6 -- ROM write dropped
            0x3439, 0x00DF, 0xF002, // MOVE.W ($DFF002).L,D2 -- custom chip page
            0x23FC, 0xFFFF, 0xFFFF, 0x00DE, 0x0002, // MOVE.L #-1,($DE0002).L
            0x2639, 0x00DE, 0x0002, // MOVE.L ($DE0002).L,D3
            0x23FC, 0x1111, 0x1111, 0x4000, 0x0000, // MOVE.L #$11111111,($40000000).L
            0x2E39, 0x4000, 0x0000, // MOVE.L ($40000000).L,D7 -- above every region
        ];
        let mut words: Vec<u16> = vec![0x7802]; // MOVEQ #2,D4: three passes
        words.extend_from_slice(&body);
        // DBRA D4 back to the first body word (displacement is relative
        // to the word after the opcode).
        let disp = -((body.len() as i32) * 2 + 2);
        words.extend_from_slice(&[0x51CC, disp as i16 as u16, 0xA000]);

        let run = |jit: bool| {
            let mut mem = FlatMemory::from_layout(&layout);
            load_words(&mut mem, TRAP_TABLE_END, &words);
            let mut cpu = M68kCpu::with_config(CpuType::M68020, false);
            cpu.set_jit(jit);
            cpu.set_pc(TRAP_TABLE_END);
            let reason = cpu.run(&mut mem);
            let regs: Vec<u32> = [0, 1, 2, 3, 5, 6, 7]
                .into_iter()
                .map(|n| cpu.data_register(DataRegister(n)))
                .collect();
            (reason, regs, cpu.data_register(DataRegister(4)) & 0xFFFF)
        };
        let interp = run(false);
        assert!(
            matches!(interp.0, StopReason::Trap(_)),
            "ran to the trap: {:?}",
            interp.0
        );
        assert_eq!(interp.1, [0; 7], "every read of unmapped space is 0");
        assert_eq!(interp.2, 0xFFFF, "the loop ran to completion");
        assert_eq!(run(true), interp, "the JIT agrees with the interpreter");
    }

    /// Test: guest-CPU bus accesses are counted through the
    /// `m68k::AddressBus` impl, and volamos's *own* access to guest memory
    /// through `AddressSpace` is not.
    ///
    /// That separation is the whole meaning of the number: the CLI reports
    /// it as the traffic the emulated CPU put on the bus, so if a native
    /// library handler's reads and writes leaked into it the figure would
    /// be neither guest bus traffic nor anything else useful.
    #[test]
    fn bus_access_counts_track_the_cpu_not_the_runtimes_own_memory_access() {
        use m68k::AddressBus;

        let mut mem = FlatMemory::new(0x1_0000);
        assert_eq!(mem.access_counts(), (0, 0), "nothing has touched the bus");

        // What volamos's own handlers do: AddressSpace, not AddressBus.
        AddressSpace::write_u32(&mut mem, 0x100, 0xDEAD_BEEF);
        let _ = AddressSpace::read_u32(&mem, 0x100);
        assert_eq!(
            mem.access_counts(),
            (0, 0),
            "the runtime's own AddressSpace access is not guest bus traffic"
        );

        // What the emulated CPU does: AddressBus.
        let _ = AddressBus::read_byte(&mut mem, 0x100);
        let _ = AddressBus::read_word(&mut mem, 0x100);
        let _ = AddressBus::read_long(&mut mem, 0x100);
        AddressBus::write_byte(&mut mem, 0x200, 1);
        AddressBus::write_word(&mut mem, 0x200, 2);
        assert_eq!(
            mem.access_counts(),
            (3, 2),
            "each CPU-side access counts once, regardless of width"
        );
        assert_eq!(
            AddressSpace::bus_access_counts(&mem),
            (3, 2),
            "the trait method reports the same counts"
        );
    }

    /// Runs a `MOVEQ #1,D1; ADDQ.L #1,D0; BRA.S *-2` loop (D0 counts the
    /// ADDQs) with `limits`, through the interpreter, the JIT, or the
    /// `--clock-mhz` cycle path, and returns why it stopped and D0.
    fn run_limited_loop(mode: &str, limits: crate::cpu::RunLimits) -> (StopReason, u32) {
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        match mode {
            "jit" => cpu.set_jit(true),
            "cycles" => cpu.set_clock_mhz(Some(7.09)),
            _ => {}
        }
        let start = cpu.pc();
        load_words(&mut mem, start, &[0x7201, 0x5280, 0x60FC]);
        cpu.set_run_limits(limits);
        let reason = cpu.run(&mut mem);
        (reason, cpu.data_register(DataRegister(0)))
    }

    #[test]
    fn an_instruction_budget_stops_a_call_free_loop_at_the_same_instruction_every_way() {
        for mode in ["interpreter", "jit", "cycles"] {
            let limits = crate::cpu::RunLimits {
                max_instructions: Some(3_000_001),
                ..Default::default()
            };
            let used = limits.used.clone();
            let (reason, d0) = run_limited_loop(mode, limits);
            assert_eq!(
                reason,
                StopReason::LimitReached(crate::cpu::LimitKind::Instructions),
                "{mode}"
            );
            // MOVEQ, then 1,500,000 ADDQ/BRA pairs.
            assert_eq!(
                used.load(std::sync::atomic::Ordering::Relaxed),
                3_000_001,
                "{mode}"
            );
            assert_eq!(d0, 1_500_000, "{mode}");
        }
    }

    #[test]
    fn a_raised_stop_flag_stops_a_call_free_loop() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        for mode in ["interpreter", "jit", "cycles"] {
            let limits = crate::cpu::RunLimits {
                stop: Some(stop.clone()),
                ..Default::default()
            };
            let (reason, _) = run_limited_loop(mode, limits);
            assert_eq!(
                reason,
                StopReason::LimitReached(crate::cpu::LimitKind::Stopped),
                "{mode}"
            );
        }
    }

    /// Issue #471: a stop flag raised while the CPU is in the middle of
    /// a call-free loop is seen within `LIMIT_CHECK_BATCH` instructions
    /// of being raised -- the guarantee the `--timeout` watchdog's
    /// latency rests on, stated in instructions rather than time.
    ///
    /// The flag is raised from another thread once the loop has
    /// published its first batch, so the raise lands inside a run, not
    /// before it (`a_raised_stop_flag_stops_a_call_free_loop` covers
    /// that). The count is read *after* the raise: every batch published
    /// by then was followed by at most one check that missed the flag,
    /// so the CPU stops within one more batch of that count, whichever
    /// side of a check the raise landed on. Read before the raise, the
    /// count could miss a batch published in between and the bound would
    /// be off by one batch.
    #[test]
    fn a_raised_stop_flag_is_seen_within_one_check_batch() {
        use std::sync::atomic::Ordering;
        for mode in ["interpreter", "jit", "cycles"] {
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let limits = crate::cpu::RunLimits {
                stop: Some(stop.clone()),
                ..Default::default()
            };
            let used = limits.used.clone();
            let raiser = {
                let (stop, used) = (stop.clone(), used.clone());
                std::thread::spawn(move || {
                    let started = std::time::Instant::now();
                    while used.load(Ordering::Relaxed) == 0 {
                        assert!(
                            started.elapsed() < std::time::Duration::from_secs(60),
                            "{mode}: the loop never published a batch"
                        );
                        std::thread::yield_now();
                    }
                    stop.store(true, Ordering::Relaxed);
                    used.load(Ordering::Relaxed)
                })
            };
            let (reason, _) = run_limited_loop(mode, limits);
            let seen_at_raise = raiser.join().expect("the raising thread panicked");
            assert_eq!(
                reason,
                StopReason::LimitReached(crate::cpu::LimitKind::Stopped),
                "{mode}"
            );
            let ran = used.load(Ordering::Relaxed);
            assert!(
                ran - seen_at_raise <= u64::from(LIMIT_CHECK_BATCH),
                "{mode}: the flag raised at {seen_at_raise} instructions was seen at {ran}, \
                 more than LIMIT_CHECK_BATCH ({LIMIT_CHECK_BATCH}) later"
            );
        }
    }

    /// Issue #471: `RunLimits::phase` is odd while `run` executes guest
    /// instructions and even once it has returned to the host, through
    /// every run path, so the `--timeout` watchdog can tell a slow guest
    /// from a blocked one.
    #[test]
    fn run_switches_the_shared_phase_into_guest_code_and_back() {
        use std::sync::atomic::Ordering;
        for mode in ["interpreter", "jit", "cycles"] {
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            let limits = crate::cpu::RunLimits {
                stop: Some(stop.clone()),
                ..Default::default()
            };
            let phase = limits.phase.clone();
            assert!(crate::cpu::RunLimits::phase_is_host(0));
            let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
            match mode {
                "jit" => cpu.set_jit(true),
                "cycles" => cpu.set_clock_mhz(Some(7.09)),
                _ => {}
            }
            // An A-line trap: the run returns to the host at once.
            load_words(&mut mem, cpu.pc(), &[0xA001]);
            cpu.set_run_limits(limits);
            stop.store(false, Ordering::Relaxed);
            assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)), "{mode}");
            // Entered guest code (1) and came back (2).
            assert_eq!(phase.load(Ordering::Relaxed), 2, "{mode}");
            assert!(crate::cpu::RunLimits::phase_is_host(2));
            assert!(!crate::cpu::RunLimits::phase_is_host(1));
            // A run that ends on a limit is still a round trip.
            stop.store(true, Ordering::Relaxed);
            assert_eq!(
                cpu.run(&mut mem),
                StopReason::LimitReached(crate::cpu::LimitKind::Stopped),
                "{mode}"
            );
            assert_eq!(phase.load(Ordering::Relaxed), 4, "{mode}");
        }
    }

    #[test]
    fn emulated_cycles_and_clock_hz_default_to_zero_and_none() {
        // Every backend's default posture, per Cpu::emulated_cycles'/
        // Cpu::clock_hz's own doc comments -- these defaults are what
        // makes adding both trait methods non-breaking for any other
        // Cpu implementation that predates issue #102.
        let cpu = M68kCpu::new();
        assert_eq!(Cpu::emulated_cycles(&cpu), 0);
        assert_eq!(Cpu::clock_hz(&cpu), None);
    }

    #[test]
    fn set_clock_mhz_none_leaves_run_on_the_ordinary_run_batch_path() {
        // With no clock-mhz mode installed, `Cpu::run` must take exactly
        // the same run_batch path it always has -- this is the "strictly
        // additive, zero behaviour change when the flag is absent"
        // requirement from issue #102. set_clock_mhz(None) (the same
        // thing M68kCpu::new()/with_config() already leave it at) must
        // not, on its own, start counting cycles.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_clock_mhz(None);
        let start = cpu.pc();
        // MOVEQ.L #5, D0, then an A-line trap so `run` (which executes
        // until a trap/halt, unlike `step`) has somewhere to stop.
        load_words(&mut mem, start, &[0x7005, 0xA000]);

        let reason = cpu.run(&mut mem);

        assert!(matches!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                ..
            })
        ));
        assert_eq!(cpu.data_register(DataRegister(0)), 5);
        assert_eq!(cpu.emulated_cycles(), 0);
        assert_eq!(cpu.clock_hz(), None);
    }

    #[test]
    fn clock_mhz_mode_accumulates_real_cycles_and_still_reports_traps() {
        // A DBRA-based loop, same shape as
        // jit_batch_execution_matches_interpreter_for_a_backward_branch_loop
        // above, run through the run_for_cycles path instead. Two
        // things this pins down: (1) the trap the loop ends on is still
        // reported exactly like every other execution mode, and (2)
        // Cpu::emulated_cycles() actually goes up -- a MOVEQ/NOP/DBRA
        // sequence executed 5 times plus the trapping opcode fetch is
        // dozens of real 68000 cycles, so any plausible lower bound
        // catches "never accumulated anything" without pinning this
        // test to the m68k crate's exact per-instruction cycle counts
        // (an internal detail of that crate, not this one).
        let words: &[u16] = &[
            0x7004, // MOVEQ #4, D0
            0x4E71, // [loop] NOP
            0x51C8, 0xFFFC, // DBRA D0, loop (disp = -4)
            0xA000, // A-line trap: stop here
        ];
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, words);
        let mut cpu = M68kCpu::new();
        cpu.set_clock_mhz(Some(25.0));
        cpu.set_pc(TRAP_TABLE_END);

        let reason = cpu.run(&mut mem);

        assert!(matches!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                ..
            })
        ));
        // DBRA is a word-sized decrement: D0 started at 4 (from MOVEQ,
        // zero-extended in the high word), looped 5 times down to -1 as
        // a 16-bit value (0xFFFF), leaving the high word untouched.
        assert_eq!(cpu.data_register(DataRegister(0)), 0x0000_FFFF);
        assert!(
            cpu.emulated_cycles() >= 20,
            "expected at least 20 real 68000 cycles for a 5-iteration NOP/DBRA loop, got {}",
            cpu.emulated_cycles()
        );
        assert_eq!(cpu.clock_hz(), Some(25_000_000.0));
    }

    /// Runs `loop: divu d1,d2; subq.l #1,d3; bne loop` for `iterations` iterations
    /// under `--clock-mhz` and returns the emulated cycles. `DIVU` is a hundred or so
    /// cycles, so a billion cycles is a few million iterations, not a few hundred
    /// million.
    fn divu_loop_cycles(iterations: u32) -> u64 {
        let words: &[u16] = &[
            0x7201, // MOVEQ #1,D1
            0x243C,
            0x0000,
            0xFFFF, // MOVE.L #$FFFF,D2
            0x263C,
            (iterations >> 16) as u16,
            iterations as u16, // MOVE.L #n,D3
            0x84C1,            // [loop] DIVU D1,D2
            0x5383,            // SUBQ.L #1,D3
            0x66FA,            // BNE loop
            0xA000,            // A-line trap: stop here
        ];
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, words);
        let mut cpu = M68kCpu::new();
        cpu.set_clock_mhz(Some(7.09));
        cpu.set_pc(TRAP_TABLE_END);
        let reason = cpu.run(&mut mem);
        assert!(matches!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                ..
            })
        ));
        assert_eq!(cpu.data_register(DataRegister(3)), 0);
        cpu.emulated_cycles()
    }

    /// A program that runs more than one batch of cycles without a library call (and
    /// more than the `i32::MAX` a batch once was) loses none of them (issue #621): the
    /// crate finishes the instruction that exhausts a batch, whose count then does not
    /// fit an `i32` (m68k 0.18.4 wrapped it negative and the whole batch was dropped;
    /// 0.19.0 saturates and drops the overshoot, which this test, being exact, sees).
    /// The total is exactly the loop's own cost per iteration times its iterations.
    #[test]
    fn clock_mhz_mode_loses_no_cycles_when_a_batch_runs_out_of_budget() {
        let (a, b) = (divu_loop_cycles(1000), divu_loop_cycles(2000));
        let per_iteration = (b - a) / 1000;
        assert!(per_iteration >= 100, "DIVU alone is more: {per_iteration}");
        // Past 2^31 cycles: more than one batch, and the old budget's overflow.
        let iterations = (u64::from(u32::MAX) / 2 / per_iteration * 11 / 10) as u32 + 1;
        let expected = a + u64::from(iterations - 1000) * per_iteration;
        assert!(expected > 1 << 31);
        assert_eq!(divu_loop_cycles(iterations), expected);
    }

    #[test]
    fn clock_mhz_mode_also_reports_pc_out_of_bounds() {
        // Same guarantee as jit_mode_also_reports_pc_out_of_bounds above,
        // for the third execution path Cpu::run can now take.
        let (mut cpu, mut mem) = new_cpu_with_memory(TEST_MEM_SIZE);
        cpu.set_clock_mhz(Some(7.0));
        cpu.set_pc(0xFFFF_FFD1);

        let reason = cpu.run(&mut mem);

        assert_eq!(reason, StopReason::PcOutOfBounds { pc: 0xFFFF_FFD1 });
    }

    // --- --cache (issue #148): instruction cache model, end to end ---

    /// Builds a loop (`MOVEQ #iterations,D0`, then `nop_count` NOPs,
    /// then `DBRA D0,<back to the first NOP>`, then an A-line trap to
    /// stop) at [`TRAP_TABLE_END`] in a fresh `--cpu 68020` memory --
    /// `--cache`'s model only feeds the `m68k` crate's 68020/68030/68060
    /// timing tables (see the CLI's `--cache` doc), so a 68000 loop
    /// here would prove nothing about whether the model actually
    /// reaches real cycle counts.
    fn icache_loop_cpu_and_mem(nop_count: usize, iterations: i16) -> (M68kCpu, FlatMemory) {
        let mut words = vec![0x7000 | (iterations as u16 & 0xFF)]; // MOVEQ #iterations, D0
        words.extend(std::iter::repeat_n(0x4E71u16, nop_count)); // NOP * nop_count
        // DBRA D0, loop -- branch displacement is relative to the
        // extension word itself (PC+2 at execution time), back to the
        // first NOP (one word after the MOVEQ).
        let disp = -(2 * nop_count as i32 + 2);
        words.push(0x51C8);
        words.push(disp as u16);
        words.push(0xA000); // A-line trap: stop here

        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut cpu = M68kCpu::with_config(CpuType::M68020, false);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.set_clock_mhz(Some(25.0));
        (cpu, mem)
    }

    /// 400 independent `addq.l #1,dN` (pairable on a superscalar 060)
    /// then an A-line stop, run under `--clock-mhz` on `cpu_type`.
    fn pairable_loop_cycles(cpu_type: CpuType) -> u64 {
        let mut words = Vec::new();
        for i in 0..400u16 {
            words.push(0x5280 | (i % 5)); // addq.l #1,d0..d4
        }
        words.push(0xA000);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut cpu = M68kCpu::with_config(cpu_type, false);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.set_clock_mhz(Some(25.0));
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
        cpu.emulated_cycles()
    }

    /// `n` NOPs then an A-line stop, on `cpu_type`, with the fetch-stall
    /// model installed iff `stall` -- returns the emulated cycles.
    fn nop_run_cycles(cpu_type: CpuType, n: usize, stall: Option<f64>) -> u64 {
        let mut words = vec![0x4E71; n];
        words.push(0xA000);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        if let Some(fill) = stall {
            mem.enable_fetch_stall(4096, 16, 4, fill);
        }
        let mut cpu = M68kCpu::with_config(cpu_type, false);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.set_clock_mhz(Some(25.0));
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
        cpu.emulated_cycles()
    }

    #[test]
    fn a_68040_is_charged_for_instruction_fetch_misses_once_a_fill_cost_is_installed() {
        // 64 NOPs = 128 bytes = 8 cold 16-byte lines, and the stop word
        // starts a ninth. The crate's own 040 table assumes every fetch
        // hits, so the entire difference is our billed stalls.
        let base = nop_run_cycles(CpuType::M68040, 64, None);
        let billed = nop_run_cycles(CpuType::M68040, 64, Some(10.0));
        assert_eq!(
            billed - base,
            90,
            "9 line fills at 10 clocks, got {base} -> {billed}"
        );
    }

    #[test]
    fn the_fetch_stall_hook_moves_the_68020_and_68030_but_not_the_68060() {
        // m68k 0.19.0: the 68020 and 68030 models add the reported fetch
        // stall too (it is for the wait states of a slow bus on top of the
        // cached/uncached table case they pick from residency), where
        // 0.18's documented only the 68040 doing so. The 68060 still
        // ignores it. Compared against a zero fill cost, not against no
        // model at all: installing the 16-byte-line cache changes what
        // those models see as resident, which is a separate effect from
        // the stall value.
        //
        // The CLI installs the fill cost for the 68040 family alone
        // (`enable_fetch_stall_for_cpu`), so this is not reachable from the
        // flags: a 68020/68030 never has a stall reported.
        assert_eq!(
            nop_run_cycles(CpuType::M68060, 64, Some(0.0)),
            nop_run_cycles(CpuType::M68060, 64, Some(10.0)),
            "M68060"
        );
        for cpu in [CpuType::M68020, CpuType::M68030] {
            let (base, billed) = (
                nop_run_cycles(cpu, 64, Some(0.0)),
                nop_run_cycles(cpu, 64, Some(10.0)),
            );
            assert_eq!(
                billed - base,
                90,
                "{cpu:?}: 9 line fills at 10 clocks, got {base} -> {billed}"
            );
        }
    }

    #[test]
    fn a_68060_starts_superscalar_like_a_booted_machine() {
        // 68060.library sets PCR.ESS at boot; the crate pairs
        // instructions only once it's set. Independent addq's pair on
        // the real part, so the 060 must come out well under one cycle
        // per instruction -- scalar would cost at least 1 each.
        let cycles = pairable_loop_cycles(CpuType::M68060);
        assert!(
            cycles < 400,
            "a superscalar 060 should pair independent addq's (< 1 cycle each), got {cycles} \
             cycles for 400 instructions -- PCR.ESS is not being set at construction"
        );
    }

    /// A profile charges each executed instruction once, however often the
    /// run is stopped and resumed (issue #456): a stop before an instruction
    /// runs must not leave it to be charged twice.
    #[test]
    fn a_preempted_run_charges_each_instruction_to_the_profile_once() {
        let mut words = vec![0x5280; 50]; // addq.l #1,d0
        words.push(0xA000);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut cpu = M68kCpu::with_config(CpuType::M68000, false);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.enable_profile(None);
        for _ in 0..3 {
            cpu.set_preempt_deadline(Some(std::time::Instant::now()));
            assert!(matches!(cpu.run(&mut mem), StopReason::Preempted));
        }
        cpu.set_preempt_deadline(None);
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
        let profile = cpu.take_profile().expect("a profile");
        assert_eq!(profile.total().instructions, 50);
        assert_eq!(profile.by_pc()[&TRAP_TABLE_END].instructions, 1);
    }

    /// An instruction the loop stops at without running -- a `TRAP` -- is not
    /// charged, even though the host moves the program counter past it
    /// before the next run.
    #[test]
    fn a_trap_instruction_the_host_steps_over_is_not_charged_to_the_profile() {
        // addq x3 ; trap #0 ; addq x2 ; A-line stop
        let mut words = vec![0x5280; 3];
        words.push(0x4E40);
        words.extend([0x5280; 2]);
        words.push(0xA000);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut cpu = M68kCpu::with_config(CpuType::M68000, false);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.enable_profile(None);
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
        cpu.set_pc(TRAP_TABLE_END + 8); // past the TRAP, as a handler would
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
        let profile = cpu.take_profile().expect("a profile");
        assert_eq!(profile.total().instructions, 5);
    }

    #[test]
    fn only_the_68060_gets_pcr_ess() {
        let mut cpu = M68kCpu::with_config(CpuType::M68060, false);
        assert_ne!(cpu.core.pcr & m68k::core::cpu::PCR_ESS, 0);
        cpu = M68kCpu::with_config(CpuType::M68040, false);
        assert_eq!(cpu.core.pcr & m68k::core::cpu::PCR_ESS, 0);
    }

    /// A counted `subq.l #1,d0 ; bne.s` loop of `n` iterations then an
    /// A-line stop, under `--clock-mhz`, behind `prefix` (instructions run
    /// first). `edit_cacr` adjusts the CPU's CACR before the run. Returns
    /// `(emulated cycles, final CACR)`.
    fn branch_loop_run(
        cpu_type: CpuType,
        n: u32,
        prefix: &[u16],
        edit_cacr: impl Fn(u32) -> u32,
    ) -> (u64, u32) {
        let mut words = prefix.to_vec();
        words.extend_from_slice(&[
            0x203C,
            (n >> 16) as u16,
            n as u16, // move.l #n,d0
            0x5380,   // loop: subq.l #1,d0
            0x66FC,   // bne.s loop
            0xA000,
        ]);
        let mut mem = FlatMemory::new(TEST_MEM_SIZE);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut cpu = M68kCpu::with_config(cpu_type, false);
        cpu.core.cacr = edit_cacr(cpu.core.cacr);
        cpu.set_pc(TRAP_TABLE_END);
        cpu.set_clock_mhz(Some(25.0));
        assert!(matches!(cpu.run(&mut mem), StopReason::Trap(_)));
        (cpu.emulated_cycles(), cpu.core.cacr)
    }

    #[test]
    fn a_68060_starts_with_the_cacr_bits_68060_library_sets_at_boot() {
        // From the real 68060.library's init routine: ESB, then EBC (and
        // ESS in PCR). EDC/EIC match CACHE_BITS_DEFAULT's "both caches on".
        use m68k::core::cpu::{CACR_060_EBC, CACR_060_EDC, CACR_060_EIC, CACR_060_ESB};
        let cpu = M68kCpu::with_config(CpuType::M68060, false);
        let want = CACR_060_EBC | CACR_060_ESB | CACR_060_EDC | CACR_060_EIC;
        assert_eq!(cpu.core.cacr & want, want);
        // CABC/CUBC (clear-branch-cache requests) are one-shot, never held.
        assert_eq!(
            cpu.core.cacr & (m68k::core::cpu::CACR_060_CABC | m68k::core::cpu::CACR_060_CUBC),
            0
        );
    }

    #[test]
    fn only_the_68060_starts_with_a_branch_cache() {
        for cpu_type in [
            CpuType::M68000,
            CpuType::M68020,
            CpuType::M68030,
            CpuType::M68040,
        ] {
            let cpu = M68kCpu::with_config(cpu_type, false);
            assert_eq!(
                cpu.core.cacr & m68k::core::cpu::CACR_060_EBC,
                0,
                "{cpu_type:?}"
            );
        }
    }

    #[test]
    fn the_68060_branch_cache_makes_a_tight_loop_cheaper_and_only_on_a_68060() {
        use m68k::core::cpu::CACR_060_EBC;
        // EBC folds a correctly predicted taken branch out of the stream.
        let (on, _) = branch_loop_run(CpuType::M68060, 1000, &[], |c| c);
        let (off, _) = branch_loop_run(CpuType::M68060, 1000, &[], |c| c & !CACR_060_EBC);
        assert!(on < off, "branch cache on: {on} cycles, off: {off}");
        // A 68040 ignores the bit: forcing it on must not change its timing
        // (so a regression that gave the 040 branch-cache costs is caught).
        let (plain, _) = branch_loop_run(CpuType::M68040, 1000, &[], |c| c);
        let (forced, _) = branch_loop_run(CpuType::M68040, 1000, &[], |c| c | CACR_060_EBC);
        assert_eq!(plain, forced);
    }

    #[test]
    fn a_guests_own_movec_to_cacr_switches_the_branch_cache_off() {
        use m68k::core::cpu::CACR_060_EBC;
        // Same-shaped prefixes, differing only in the value written:
        // `move.l #v,d1 ; movec d1,cacr`. Keeping EBC costs the same as
        // the prefix-free loop plus two instructions; clearing it must
        // cost clearly more, which the prefix alone cannot explain.
        let write = |v: u32| [0x223C, (v >> 16) as u16, v as u16, 0x4E7B, 0x1002];
        let (kept, kept_cacr) = branch_loop_run(CpuType::M68060, 1000, &write(CACR_060_EBC), |c| c);
        let (cleared, cleared_cacr) = branch_loop_run(CpuType::M68060, 1000, &write(0), |c| c);
        assert_ne!(kept_cacr & CACR_060_EBC, 0);
        assert_eq!(cleared_cacr & CACR_060_EBC, 0);
        assert!(
            cleared > kept + 500,
            "clearing EBC should add a large per-iteration cost: kept {kept}, cleared {cleared}"
        );
    }

    #[test]
    fn cache_control_keeps_the_68060s_cacr_enables_in_step() {
        use m68k::core::cpu::{CACR_060_EBC, CACR_060_EDC, CACR_060_EIC, CACR_060_ESB};
        let mut cpu = M68kCpu::with_config(CpuType::M68060, false);
        cpu.note_cache_control(0); // CacheControl(0, EnableI|EnableD)
        assert_eq!(cpu.core.cacr & (CACR_060_EIC | CACR_060_EDC), 0);
        // EBC and ESB are not CacheControl()'s to touch.
        assert_ne!(cpu.core.cacr & (CACR_060_EBC | CACR_060_ESB), 0);
        cpu.note_cache_control(1 << 0); // instruction cache only
        assert_ne!(cpu.core.cacr & CACR_060_EIC, 0);
        assert_eq!(cpu.core.cacr & CACR_060_EDC, 0);
        cpu.note_cache_control(1 << 8); // data cache only
        assert_eq!(cpu.core.cacr & CACR_060_EIC, 0);
        assert_ne!(cpu.core.cacr & CACR_060_EDC, 0);
        // Other models keep no such image.
        let mut cpu = M68kCpu::with_config(CpuType::M68040, false);
        let before = cpu.core.cacr;
        cpu.note_cache_control(0);
        assert_eq!(cpu.core.cacr, before);
    }

    #[test]
    fn enable_icache_makes_a_cache_thrashing_loop_cost_more_cycles_under_clock_mhz() {
        // 200 NOPs (400 bytes = 100 4-byte lines) is comfortably more
        // than a 256-byte/64-line --cpu 68020 cache can hold, so every
        // iteration evicts the lines the *previous* iteration needs --
        // real thrashing, not a model that happens to never miss.
        const NOP_COUNT: usize = 200;
        const ICACHE_SIZE_68020: u32 = 256;

        let (mut cpu, mut mem) = icache_loop_cpu_and_mem(NOP_COUNT, 2);
        let reason = cpu.run(&mut mem);
        assert!(matches!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                ..
            })
        ));
        let cycles_without_cache = cpu.emulated_cycles();

        let (mut cpu, mut mem) = icache_loop_cpu_and_mem(NOP_COUNT, 2);
        mem.enable_icache(ICACHE_SIZE_68020);
        let reason = cpu.run(&mut mem);
        assert!(matches!(
            reason,
            StopReason::Trap(TrapInfo {
                kind: TrapKind::ALine { opcode: 0xA000 },
                ..
            })
        ));
        let cycles_with_cache = cpu.emulated_cycles();

        assert!(
            cycles_with_cache > cycles_without_cache,
            "a thrashing loop should cost strictly more cycles once --cache's model can \
             actually report a miss (without it, every fetch is an unconditional hit, the \
             68020 timing tables' best case) -- got {cycles_without_cache} without --cache, \
             {cycles_with_cache} with it"
        );
    }

    #[test]
    fn enable_icache_a_loop_that_fits_entirely_in_the_cache_warms_up_once_then_costs_nothing_more()
    {
        // 20 NOPs (40 bytes = 10 lines) comfortably fits in a 256-byte
        // cache with room to spare, so it costs a one-time miss
        // penalty filling the cache on the loop's first pass, then
        // settles into all-hits -- unlike the thrashing case above,
        // where every single pass re-misses. Proved by comparing the
        // cost of two *additional* iterations once already warmed up
        // (iterations 4 vs. 6) against the same delta without --cache
        // at all: if those match exactly, nothing past the first pass
        // cost anything extra.
        const NOP_COUNT: usize = 20;
        const ICACHE_SIZE_68020: u32 = 256;

        let cycles_without_cache = |iterations| {
            let (mut cpu, mut mem) = icache_loop_cpu_and_mem(NOP_COUNT, iterations);
            cpu.run(&mut mem);
            cpu.emulated_cycles()
        };
        let cycles_with_cache = |iterations| {
            let (mut cpu, mut mem) = icache_loop_cpu_and_mem(NOP_COUNT, iterations);
            mem.enable_icache(ICACHE_SIZE_68020);
            cpu.run(&mut mem);
            cpu.emulated_cycles()
        };

        let delta_without_cache = cycles_without_cache(6) - cycles_without_cache(4);
        let delta_with_cache = cycles_with_cache(6) - cycles_with_cache(4);
        assert_eq!(
            delta_with_cache, delta_without_cache,
            "once warmed up, two more iterations of a loop that fits entirely in the cache \
             must cost exactly what they'd cost with no cache model at all (all hits)"
        );

        // And the model genuinely did something: the *first* iteration
        // (a cold cache) really did cost more with --cache than
        // without, or this test would prove nothing about the model
        // actually being consulted.
        assert!(
            cycles_with_cache(1) > cycles_without_cache(1),
            "the very first pass through a cold cache should still record real misses"
        );
    }

    #[test]
    fn task_switch_snapshot_round_trips_the_fpu_registers_359() {
        // A task blocked mid-computation (pthread_mutex_lock, Delay, a
        // semaphore wait) must get its FP registers back after another
        // task has used the FPU.
        let mut cpu = M68kCpu::new();
        let mut state = cpu.fpu_state().expect("the m68k backend has an FPU");
        state.fp[2] = (0x4000, 0xC000_0000_0000_0000);
        state.fpcr = 0x3400;
        state.fpsr = 0x0800_0000;
        state.fpiar = 0x1234;
        cpu.set_fpu_state(&state);
        let snapshot = crate::cpu::capture(&cpu);

        let mut other = state;
        other.fp[2] = (0xBFFF, 0x8000_0000_0000_0000);
        other.fpcr = 0;
        cpu.set_fpu_state(&other);
        assert_ne!(cpu.fpu_state(), Some(state));

        crate::cpu::restore(&mut cpu, &snapshot);
        assert_eq!(cpu.fpu_state(), Some(state));
    }
}
