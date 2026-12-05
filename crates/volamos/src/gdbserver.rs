//! `--gdbserver`: a GDB Remote Serial Protocol stub for the guest program.
//!
//! [`serve`] replaces [`Runtime::run`]. It waits for gdb to connect with
//! the program loaded and stopped at its first instruction, then runs it
//! under gdb's control. The protocol (packets, acknowledgements, gdb's
//! initial queries) is implemented by the `gdbstub` crate; this module is
//! its target.
//!
//! # Target description
//!
//! No target description is sent, so gdb uses its built-in m68k register
//! layout, which [`M68kRegisters`] serializes. This also works with a gdb
//! built without XML support, and it is the layout bgdbserver (the debug
//! server that runs on an Amiga) uses with m68k-amigaos-gdb.
//!
//! `qOffsets` reports the relocation offsets of the program's code, data
//! and BSS: see [`ProgramOffsets`]. gdb reads its symbols from the hunk
//! file and relocates them to the load addresses with these.
//!
//! The overlay, `--workbench` and `--shell` paths load the program through
//! the guest's own `LoadSeg`, and report no offsets yet.
//!
//! # Breakpoints
//!
//! Breakpoints are a list of addresses that [`Runtime::run_debug`]
//! compares the program counter against. Guest code is never patched, so
//! a breakpoint works in code shared by several tasks or run under
//! `Forbid()`, and needs no support from the guest's operating system.
//! The stub advertises `Z0` so that gdb does not patch memory itself.
//!
//! # Stopping the guest
//!
//! Stopping the CPU stops every guest task: the runtime switches tasks
//! between library calls, not on a timer, so no guest code runs while
//! the program is stopped in gdb.
//!
//! An interrupt from gdb (Ctrl-C) is detected between slices of
//! [`RUN_SLICE`] instructions, and after the first library call that ends
//! more than [`POLL_INTERVAL`] into a slice. A guest blocked inside a
//! library call (reading the console, waiting for a signal) is executing
//! host code, and is interrupted when the call returns.
//!
//! A runtime error (a wild jump, an illegal instruction, an unimplemented
//! library call) is reported to gdb as a signal, with the registers and
//! memory in the state of the failure. The error still ends the run when
//! gdb detaches or continues.
//!
//! Under `--sanitize`, an instruction's first violation at each PC is
//! reported as `SIGSEGV` after the instruction ([`DebugStop::Violation`]);
//! the program can continue.
//!
//! # Starting without gdb
//!
//! With `--gdbserver-nowait` ([`Start::AtOnce`]) the program starts
//! immediately and runs through [`Runtime::run`], with the JIT if
//! enabled, until gdb connects or the run fails: see [`run_unattended`].
//! The session is then the same as with gdb attached from the start.
//! When it ends with the program still running, the program continues
//! and gdb can attach again.
//!
//! # Limitations
//!
//! - **Tasks.** gdb sees a single thread, with the registers of the
//!   current guest task. A step or a continue across a task switch (a
//!   `Wait`, a `Permit`) stops in another task, on that task's stack, and
//!   a breakpoint in code shared by several tasks stops in any of them.
//! - **Nested programs.** A program started with `System()` or `Execute()`
//!   runs in a separate runtime and is not debugged: it runs to completion
//!   while the debugged program is inside the call.
//! - **The JIT.** A debugged guest runs through [`Cpu::run_watched`], as
//!   under `--no-jit`, until gdb detaches.
//! - **24-bit addressing.** Breakpoints are compared with the full 32-bit
//!   program counter. On a CPU with a 24-bit address bus, a jump through
//!   a pointer with flag bits in its top byte does not match a breakpoint
//!   on the code it reaches.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::marker::PhantomData;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gdbstub::arch::{Arch, RegId, Registers};
use gdbstub::common::Signal;
use gdbstub::conn::{Connection, ConnectionExt};
use gdbstub::stub::run_blocking::{BlockingEventLoop, Event, WaitForStopReasonError};
use gdbstub::stub::{DisconnectReason, GdbStub, SingleThreadStopReason};
use gdbstub::target::ext::base::BaseOps;
use gdbstub::target::ext::base::single_register_access::{
    SingleRegisterAccess, SingleRegisterAccessOps,
};
use gdbstub::target::ext::base::singlethread::{
    SingleThreadBase, SingleThreadResume, SingleThreadResumeOps, SingleThreadSingleStep,
    SingleThreadSingleStepOps,
};
use gdbstub::target::ext::breakpoints::{
    Breakpoints, BreakpointsOps, SwBreakpoint, SwBreakpointOps,
};
use gdbstub::target::ext::exec_file::{ExecFile, ExecFileOps};
use gdbstub::target::ext::host_io::{
    HostIo, HostIoClose, HostIoCloseOps, HostIoErrno, HostIoError, HostIoFstat, HostIoFstatOps,
    HostIoOpen, HostIoOpenFlags, HostIoOpenMode, HostIoOpenOps, HostIoOps, HostIoPread,
    HostIoPreadOps, HostIoResult, HostIoStat,
};
use gdbstub::target::ext::libraries::{Libraries, LibrariesOps};
use gdbstub::target::ext::monitor_cmd::{ConsoleOutput, MonitorCmd, MonitorCmdOps, outputln};
use gdbstub::target::ext::section_offsets::{Offsets, SectionOffsets, SectionOffsetsOps};
use gdbstub::target::{Target, TargetError, TargetResult};

use volamos_core::backend::M68kCpu;
use volamos_core::cpu::{AddressRegister, Cpu, DataRegister, FpuState, LimitKind, RunLimits};
use volamos_core::debugelf;
use volamos_core::dispatch::{
    DebugLimits, DebugStop, Runtime, RuntimeError, TraceEvent, is_runtime_stub,
};
use volamos_core::exectask::{host_break_pending, put_back_host_break, take_pending_host_break};
use volamos_core::loader::{HunkFile, HunkKind, LoadResult};
use volamos_core::memory::AddressSpace;
use volamos_core::sanitize::ShadowState;

/// How many instructions a continuing guest runs between two polls of the
/// connection for an interrupt from gdb. Small enough that Ctrl-C feels
/// immediate, large enough that the cost of the polls is negligible.
const RUN_SLICE: u64 = 100_000;

/// The longest a continuing guest runs between two polls of the
/// connection. [`RUN_SLICE`] bounds instructions, but a library call can
/// take any time, so a guest that mostly waits in library calls is
/// bounded by this deadline instead.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long a connection to a running program (`--gdbserver-nowait`) has
/// to send its first byte, which gdb does immediately. The listener
/// thread waits for it, so the program keeps running meanwhile.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a new connection waits for a session in progress to end
/// before it is refused. Covers a gdb that detaches and reconnects
/// immediately.
const BUSY_GRACE: Duration = Duration::from_secs(1);

/// The error for a host Ctrl-C during the wait for gdb's connection.
const INTERRUPTED: &str = "--gdbserver: interrupted while waiting for gdb";

/// How many connections are checked at once, each on its own thread for
/// up to [`FIRST_BYTE_TIMEOUT`] plus [`BUSY_GRACE`].
const MAX_OFFERS: usize = 8;

/// The size in bytes of the integer registers in a `g` packet: D0-D7,
/// A0-A7, the status register and the program counter, 32 bits each.
const INTEGER_REGISTERS_SIZE: usize = 18 * 4;

/// The size in bytes of the FPU registers that follow them: FP0-FP7 as
/// 96-bit extended values, then FPCR, FPSR and FPIAR.
const FPU_REGISTERS_SIZE: usize = 8 * 12 + 3 * 4;

/// gdb's default m68k architecture, used when the stub sends no target
/// description.
pub enum M68k {}

impl Arch for M68k {
    type Usize = u32;
    type Registers = M68kRegisters;
    type RegId = M68kRegId;
    type BreakpointKind = usize;
}

/// The registers of a `g`/`G` packet, in gdb's m68k order: D0-D7, A0-A7
/// (gdb calls A6 `fp` and A7 `sp`), `ps`, `pc`, then the FPU's FP0-FP7,
/// `fpcontrol`, `fpstatus` and `fpiaddr`. Everything is big-endian.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct M68kRegisters {
    d: [u32; 8],
    a: [u32; 8],
    /// gdb's `ps` is 32 bits wide; the status register is its low word.
    sr: u32,
    pc: u32,
    /// `None` for a CPU with no FPU: gdb then shows the registers as
    /// unavailable.
    fpu: Option<FpuState>,
}

impl Registers for M68kRegisters {
    type ProgramCounter = u32;

    fn pc(&self) -> u32 {
        self.pc
    }

    fn gdb_serialize(&self, mut write_byte: impl FnMut(Option<u8>)) {
        let integers = self.d.iter().chain(&self.a).chain([&self.sr, &self.pc]);
        for value in integers {
            for byte in value.to_be_bytes() {
                write_byte(Some(byte));
            }
        }
        let Some(fpu) = &self.fpu else {
            for _ in 0..FPU_REGISTERS_SIZE {
                write_byte(None);
            }
            return;
        };
        for register in fpu.fp {
            for byte in extended_to_bytes(register) {
                write_byte(Some(byte));
            }
        }
        for value in [fpu.fpcr, fpu.fpsr, fpu.fpiar] {
            for byte in value.to_be_bytes() {
                write_byte(Some(byte));
            }
        }
    }

    fn gdb_deserialize(&mut self, bytes: &[u8]) -> Result<(), ()> {
        if bytes.len() != INTEGER_REGISTERS_SIZE
            && bytes.len() != INTEGER_REGISTERS_SIZE + FPU_REGISTERS_SIZE
        {
            return Err(());
        }
        let (integers, fpu) = bytes.split_at(INTEGER_REGISTERS_SIZE);
        let mut values = be_u32s(integers);
        for register in self.d.iter_mut().chain(&mut self.a) {
            *register = values.next().ok_or(())?;
        }
        self.sr = values.next().ok_or(())?;
        self.pc = values.next().ok_or(())?;

        self.fpu = None;
        if !fpu.is_empty() {
            let (registers, control) = fpu.split_at(8 * 12);
            let mut state = FpuState::default();
            for (register, bytes) in state.fp.iter_mut().zip(registers.as_chunks().0) {
                *register = extended_from_bytes(bytes);
            }
            let mut control = be_u32s(control);
            state.fpcr = control.next().ok_or(())?;
            state.fpsr = control.next().ok_or(())?;
            state.fpiar = control.next().ok_or(())?;
            self.fpu = Some(state);
        }
        Ok(())
    }
}

/// Decodes `bytes` as big-endian 32-bit values.
fn be_u32s(bytes: &[u8]) -> impl Iterator<Item = u32> {
    bytes
        .as_chunks()
        .0
        .iter()
        .map(|&chunk| u32::from_be_bytes(chunk))
}

/// An FPU register in the 96-bit form the 68881 keeps in memory: sign and
/// exponent, sixteen zero bits, then the 64-bit mantissa.
fn extended_to_bytes((sign_exp, mantissa): (u16, u64)) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[..2].copy_from_slice(&sign_exp.to_be_bytes());
    bytes[4..].copy_from_slice(&mantissa.to_be_bytes());
    bytes
}

fn extended_from_bytes(bytes: &[u8; 12]) -> (u16, u64) {
    let sign_exp = u16::from_be_bytes([bytes[0], bytes[1]]);
    let mantissa = u64::from_be_bytes(*bytes.last_chunk().expect("twelve bytes hold eight"));
    (sign_exp, mantissa)
}

/// A register, identified by its number in gdb's m68k target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M68kRegId {
    D(u8),
    A(u8),
    Sr,
    Pc,
    Fp(u8),
    Fpcr,
    Fpsr,
    Fpiar,
}

impl RegId for M68kRegId {
    fn from_raw_id(id: usize) -> Option<(Self, Option<NonZeroUsize>)> {
        let (register, size) = match id {
            0..=7 => (Self::D(id as u8), 4),
            8..=15 => (Self::A(id as u8 - 8), 4),
            16 => (Self::Sr, 4),
            17 => (Self::Pc, 4),
            18..=25 => (Self::Fp(id as u8 - 18), 12),
            26 => (Self::Fpcr, 4),
            27 => (Self::Fpsr, 4),
            28 => (Self::Fpiar, 4),
            _ => return None,
        };
        Some((register, NonZeroUsize::new(size)))
    }
}

/// The relocation offsets of the program's code, data and BSS, as
/// reported by `qOffsets`.
///
/// A hunk file has no section addresses, but its debug information uses
/// the linker's layout: the hunks consecutively from address 0. The
/// offset of a hunk is its load address minus its linked address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProgramOffsets {
    text: u32,
    data: u32,
    bss: Option<u32>,
}

impl ProgramOffsets {
    /// The offsets of the first code, data and BSS hunks of `file`, as
    /// loaded by `load`. `None` for a file with no code hunk.
    ///
    /// gdb applies the three offsets to its text, data and BSS sections
    /// by kind, with one exception: a file with two segments is relocated
    /// by position, and the second segment gets the data offset whatever
    /// its kind (`get_offsets` in gdb's `remote.c`). A file with code and
    /// BSS but no data therefore also reports its BSS offset as the data
    /// offset.
    ///
    /// A file with only code hunks reports the text offset as the data
    /// offset too. Reporting 0 makes gdb leave a symbol file it was given
    /// at its link addresses: it takes a text offset beside a data offset
    /// of 0 for no relocation at all, which is not what the file with
    /// several code hunks and nothing else needs (found with
    /// `fixtures/multihunk`).
    ///
    /// m68k-amigaos-gdb's `get_offsets` uses the BSS offset when given.
    /// Upstream gdb applies the data offset to BSS and warns when the two
    /// differ, but it cannot read hunk files.
    ///
    /// `qOffsets` holds one offset per kind. In a file with several hunks
    /// of a kind only the first is relocated; `monitor segments` lists
    /// them all.
    fn new(file: &HunkFile, load: &LoadResult) -> Option<Self> {
        let mut linked_at = 0u32;
        let mut offsets = Vec::new();
        for (hunk, &loaded_at) in file.hunks.iter().zip(&load.hunk_addrs) {
            offsets.push((hunk.kind, loaded_at.wrapping_sub(linked_at)));
            linked_at = linked_at.wrapping_add(hunk.reserved_size as u32);
        }
        let first = |kind: HunkKind| {
            offsets
                .iter()
                .find(|(hunk_kind, _)| *hunk_kind == kind)
                .map(|&(_, offset)| offset)
        };
        let bss = first(HunkKind::Bss);
        let text = first(HunkKind::Code)?;
        Some(Self {
            text,
            data: first(HunkKind::Data).or(bss).unwrap_or(text),
            bss,
        })
    }
}

/// A loaded hunk: the address and size of its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment {
    address: u32,
    size: u32,
}

/// The hunks of `file` at their load addresses, with their kinds.
fn program_segments(file: &HunkFile, load: &LoadResult) -> Vec<(HunkKind, Segment)> {
    file.hunks
        .iter()
        .zip(&load.hunk_addrs)
        .map(|(hunk, &address)| {
            let size = hunk.reserved_size as u32;
            (hunk.kind, Segment { address, size })
        })
        .collect()
}

/// gdb's last resume request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resume {
    Step,
    Continue,
}

/// The guest program as gdb's target.
struct Debugger<'a> {
    runtime: &'a mut Runtime<M68kCpu>,
    out: &'a mut dyn Write,
    trace: &'a mut dyn FnMut(&TraceEvent),
    offsets: Option<ProgramOffsets>,
    /// The program's debug information, served to gdb as files.
    symbols: &'a [SymbolFile],
    /// How many times gdb has each of them open: each has one descriptor,
    /// opened again for each open and closed by the last close.
    symbols_open: Vec<u32>,
    /// The program's own hunks, for `monitor segments`. Empty when the
    /// program was loaded through `LoadSeg`.
    program: &'a [(HunkKind, Segment)],
    /// See [`Layout::located`].
    located: Option<(&'a HunkFile, &'a LoadResult)>,
    /// Sorted, so that [`Cpu::run_watched`] need not sort its copy.
    breakpoints: Vec<u32>,
    resume: Resume,
    /// The result of the guest's run, once it has ended: its exit code,
    /// or the error reported to gdb as a signal.
    ended: Option<Result<i32, RuntimeError>>,
    /// A host Ctrl-C that was pending when the guest last stopped, held
    /// until it resumes: see [`Self::hold_host_break`].
    host_break_at_stop: bool,
    /// Whether the guest stopped because a single step ended.
    stopped_by_step: bool,
    /// gdb resumed a run that had failed, which ends the run.
    resumed_after_failure: bool,
}

impl Debugger<'_> {
    /// Runs the guest until it stops, or until gdb sends data (`Ok(None)`,
    /// for the caller to read).
    fn run_until_event(
        &mut self,
        mut gdb_is_sending: impl FnMut() -> std::io::Result<bool>,
    ) -> std::io::Result<Option<SingleThreadStopReason<u32>>> {
        match &self.ended {
            // gdb resumed a guest whose run has failed.
            Some(Err(error)) => {
                self.resumed_after_failure = true;
                return Ok(Some(SingleThreadStopReason::Terminated(signal_for(error))));
            }
            // gdb resumed a program that exited as gdb attached.
            Some(Ok(code)) => return Ok(Some(SingleThreadStopReason::Exited(*code as u8))),
            None => {}
        }
        loop {
            if gdb_is_sending()? {
                return Ok(None);
            }
            let (budget, deadline) = match self.resume {
                Resume::Step => (1, None),
                Resume::Continue => (RUN_SLICE, Some(Instant::now() + POLL_INTERVAL)),
            };
            let mut limits = DebugLimits {
                breakpoints: &self.breakpoints,
                budget,
                deadline,
            };
            let stop = self
                .runtime
                .run_debug(&mut *self.out, Some(&mut *self.trace), &mut limits);
            let reason = match stop {
                Ok(DebugStop::BudgetExhausted) if self.resume == Resume::Continue => continue,
                Ok(DebugStop::BudgetExhausted) => SingleThreadStopReason::DoneStep,
                Ok(DebugStop::Breakpoint { .. }) => SingleThreadStopReason::SwBreak(()),
                // The program can continue: the violation is also in the
                // report at exit.
                Ok(DebugStop::Violation(violation)) => {
                    // After what the guest printed before the access.
                    let _ = self.out.flush();
                    print_violation(&violation, self.located);
                    SingleThreadStopReason::Signal(Signal::SIGSEGV)
                }
                Ok(DebugStop::Exited(code)) => {
                    self.ended = Some(Ok(code));
                    // The protocol carries only the low byte of the exit
                    // code, like a shell.
                    SingleThreadStopReason::Exited(code as u8)
                }
                Err(error) => {
                    eprintln!("volamos: gdbserver: {error}");
                    rewind_to_failure(self.runtime, &error);
                    let signal = signal_for(&error);
                    self.ended = Some(Err(error));
                    SingleThreadStopReason::Signal(signal)
                }
            };
            // Flush the guest's output before gdb prints its prompt.
            let _ = self.out.flush();
            self.hold_host_break();
            self.stopped_by_step = matches!(reason, SingleThreadStopReason::DoneStep);
            return Ok(Some(reason));
        }
    }

    /// Takes a host Ctrl-C that is pending when the guest stops, to
    /// restore it when the guest resumes: it was sent to the running
    /// program. If it stayed pending, the first Ctrl-C typed during the
    /// stop would count as a second one, which terminates volamos.
    fn hold_host_break(&mut self) {
        self.host_break_at_stop |= take_pending_host_break();
    }

    /// Discards a host Ctrl-C typed while the guest was stopped in gdb:
    /// it was not meant for the program, which would otherwise receive a
    /// break signal at its next library call after resuming. One that
    /// was pending when the guest stopped ([`Self::hold_host_break`]) is
    /// restored, unless the run has ended and no guest is left to
    /// receive it.
    ///
    /// One typed after a single step is kept as well: gdb runs `step`,
    /// `next` and the step over a breakpoint as a series of single
    /// steps, so the program is running as far as the user can tell.
    fn drop_host_break_from_the_stop(&mut self) {
        let typed_during_step = take_pending_host_break() && self.stopped_by_step;
        let held = std::mem::take(&mut self.host_break_at_stop);
        if (held || typed_during_step) && self.ended.is_none() {
            put_back_host_break();
        }
    }
}

/// Prints a sanitizer violation the program stopped at, with its source
/// location when `located` can give one, as the report at exit does.
fn print_violation(
    violation: &volamos_core::sanitize::Violation,
    located: Option<(&HunkFile, &LoadResult)>,
) {
    let at = located
        .and_then(|(file, load)| load.lookup_location(file, violation.pc))
        .map_or_else(String::new, |loc| {
            format!(" (at {})", crate::format_location(&loc))
        });
    eprintln!("volamos: gdbserver: sanitizer: {violation}{at}");
}

/// The signal reported to gdb for a run that ended in `error`.
fn signal_for(error: &RuntimeError) -> Signal {
    match error {
        RuntimeError::UnexpectedStop { .. } => Signal::SIGSEGV,
        RuntimeError::Dispatch(_) => Signal::SIGABRT,
        // `--max-instructions`.
        RuntimeError::LimitReached { .. } => Signal::SIGXCPU,
    }
}

impl Target for Debugger<'_> {
    type Arch = M68k;
    type Error = &'static str;

    #[inline(always)]
    fn base_ops(&mut self) -> BaseOps<'_, Self::Arch, Self::Error> {
        BaseOps::SingleThread(self)
    }

    #[inline(always)]
    fn support_breakpoints(&mut self) -> Option<BreakpointsOps<'_, Self>> {
        Some(self)
    }

    #[inline(always)]
    fn support_monitor_cmd(&mut self) -> Option<MonitorCmdOps<'_, Self>> {
        Some(self)
    }

    fn support_exec_file(&mut self) -> Option<ExecFileOps<'_, Self>> {
        self.program_file().is_some().then_some(self)
    }

    fn support_host_io(&mut self) -> Option<HostIoOps<'_, Self>> {
        (!self.symbols.is_empty()).then_some(self)
    }

    fn support_libraries(&mut self) -> Option<LibrariesOps<'_, Self>> {
        self.symbols
            .iter()
            .any(|f| matches!(f.role, Role::Library(_)))
            .then_some(self)
    }

    #[inline(always)]
    fn support_section_offsets(&mut self) -> Option<SectionOffsetsOps<'_, Self>> {
        if self.offsets.is_some() {
            Some(self)
        } else {
            None
        }
    }
}

impl SingleThreadBase for Debugger<'_> {
    fn read_registers(&mut self, regs: &mut M68kRegisters) -> TargetResult<(), Self> {
        let cpu = self.runtime.cpu();
        for (n, register) in regs.d.iter_mut().enumerate() {
            *register = cpu.data_register(DataRegister(n as u8));
        }
        for (n, register) in regs.a.iter_mut().enumerate() {
            *register = cpu.address_register(AddressRegister(n as u8));
        }
        regs.sr = u32::from(cpu.sr());
        regs.pc = cpu.pc();
        regs.fpu = fpu_state(cpu);
        Ok(())
    }

    fn write_registers(&mut self, regs: &M68kRegisters) -> TargetResult<(), Self> {
        let cpu = self.runtime.cpu_mut();
        for (n, &value) in regs.d.iter().enumerate() {
            cpu.set_data_register(DataRegister(n as u8), value);
        }
        for (n, &value) in regs.a.iter().enumerate() {
            cpu.set_address_register(AddressRegister(n as u8), value);
        }
        // The status register last: changing its S bit swaps A7 between
        // USP and SSP. gdb writes back the registers it read, so its A7
        // is the stack pointer of the current mode. Written after the
        // swap, it would overwrite the other mode's stack pointer.
        cpu.set_sr(regs.sr as u16);
        cpu.set_pc(regs.pc);
        if let Some(fpu) = &regs.fpu
            && cpu.has_fpu()
        {
            cpu.set_fpu_state(fpu);
        }
        Ok(())
    }

    #[inline(always)]
    fn support_single_register_access(&mut self) -> Option<SingleRegisterAccessOps<'_, (), Self>> {
        Some(self)
    }

    /// Reads memory without sanitizer checks or the side effects of a
    /// guest access. Stops at the first unmapped address.
    fn read_addrs(&mut self, start_addr: u32, data: &mut [u8]) -> TargetResult<usize, Self> {
        let mem = self.runtime.memory();
        // One mapping check for the whole block, the common case; a
        // check per byte only for a block that is partly unmapped.
        let all_mapped = u32::try_from(data.len()).is_ok_and(|len| mem.is_mapped(start_addr, len));
        let mut count = 0;
        for (addr, byte) in (start_addr..=u32::MAX).zip(data.iter_mut()) {
            if !all_mapped && !mem.is_mapped(addr, 1) {
                break;
            }
            *byte = mem.peek_u8(addr);
            count += 1;
        }
        if count == 0 && !data.is_empty() {
            return Err(TargetError::NonFatal);
        }
        Ok(count)
    }

    fn write_addrs(&mut self, start_addr: u32, data: &[u8]) -> TargetResult<(), Self> {
        let len = u32::try_from(data.len()).map_err(|_| TargetError::NonFatal)?;
        let mem = self.runtime.memory_mut();
        if !mem.is_mapped(start_addr, len) {
            return Err(TargetError::NonFatal);
        }
        // The shadow map is indexed by bus address: `poke_u8` applies the
        // address mask of a 24-bit CPU itself, the shadow map does not.
        let mask = mem.address_mask();
        for (addr, &byte) in (start_addr..=u32::MAX).zip(data) {
            mem.poke_u8(addr, byte);
            // Under `--sanitize`, a byte written by gdb is initialized,
            // so a guest read of it is not a violation. Unaddressable
            // bytes (redzones, freed blocks) keep their state.
            let addr = addr & mask;
            if let Some(shadow) = mem.shadow_mut()
                && shadow.state(addr) == ShadowState::Uninit
            {
                shadow.mark_valid(addr, 1);
            }
        }
        // The write may have patched the instruction at the program
        // counter: setting the PC invalidates the CPU's prefetch.
        let cpu = self.runtime.cpu_mut();
        let pc = cpu.pc();
        cpu.set_pc(pc);
        Ok(())
    }

    #[inline(always)]
    fn support_resume(&mut self) -> Option<SingleThreadResumeOps<'_, Self>> {
        Some(self)
    }
}

impl SingleRegisterAccess<()> for Debugger<'_> {
    fn read_register(
        &mut self,
        _tid: (),
        reg_id: M68kRegId,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        let cpu = self.runtime.cpu();
        let value = match reg_id {
            M68kRegId::D(n) => cpu.data_register(DataRegister(n)),
            M68kRegId::A(n) => cpu.address_register(AddressRegister(n)),
            M68kRegId::Sr => u32::from(cpu.sr()),
            M68kRegId::Pc => cpu.pc(),
            M68kRegId::Fp(n) => {
                let Some(fpu) = fpu_state(cpu) else {
                    return Ok(0);
                };
                let bytes = extended_to_bytes(fpu.fp[usize::from(n)]);
                buf.get_mut(..bytes.len())
                    .ok_or(TargetError::NonFatal)?
                    .copy_from_slice(&bytes);
                return Ok(bytes.len());
            }
            M68kRegId::Fpcr | M68kRegId::Fpsr | M68kRegId::Fpiar => {
                let Some(fpu) = fpu_state(cpu) else {
                    return Ok(0);
                };
                match reg_id {
                    M68kRegId::Fpcr => fpu.fpcr,
                    M68kRegId::Fpsr => fpu.fpsr,
                    _ => fpu.fpiar,
                }
            }
        };
        buf.get_mut(..4)
            .ok_or(TargetError::NonFatal)?
            .copy_from_slice(&value.to_be_bytes());
        Ok(4)
    }

    fn write_register(
        &mut self,
        _tid: (),
        reg_id: M68kRegId,
        val: &[u8],
    ) -> TargetResult<(), Self> {
        let cpu = self.runtime.cpu_mut();
        if let M68kRegId::Fp(n) = reg_id {
            let (Ok(bytes), Some(mut fpu)) = (val.try_into(), fpu_state(cpu)) else {
                return Err(TargetError::NonFatal);
            };
            fpu.fp[usize::from(n)] = extended_from_bytes(bytes);
            cpu.set_fpu_state(&fpu);
            return Ok(());
        }
        let value = u32::from_be_bytes(val.try_into().map_err(|_| TargetError::NonFatal)?);
        match reg_id {
            M68kRegId::D(n) => cpu.set_data_register(DataRegister(n), value),
            M68kRegId::A(n) => cpu.set_address_register(AddressRegister(n), value),
            M68kRegId::Sr => cpu.set_sr(value as u16),
            M68kRegId::Pc => cpu.set_pc(value),
            M68kRegId::Fp(_) => unreachable!("handled above"),
            M68kRegId::Fpcr | M68kRegId::Fpsr | M68kRegId::Fpiar => {
                let Some(mut fpu) = fpu_state(cpu) else {
                    return Err(TargetError::NonFatal);
                };
                match reg_id {
                    M68kRegId::Fpcr => fpu.fpcr = value,
                    M68kRegId::Fpsr => fpu.fpsr = value,
                    _ => fpu.fpiar = value,
                }
                cpu.set_fpu_state(&fpu);
            }
        }
        Ok(())
    }
}

impl SingleThreadResume for Debugger<'_> {
    /// gdb passes a signal to deliver when it continues from a signal
    /// stop. The guest has no signal handling, so it is ignored.
    fn resume(&mut self, _signal: Option<Signal>) -> Result<(), Self::Error> {
        self.resume = Resume::Continue;
        self.drop_host_break_from_the_stop();
        Ok(())
    }

    #[inline(always)]
    fn support_single_step(&mut self) -> Option<SingleThreadSingleStepOps<'_, Self>> {
        Some(self)
    }
}

impl SingleThreadSingleStep for Debugger<'_> {
    fn step(&mut self, _signal: Option<Signal>) -> Result<(), Self::Error> {
        self.resume = Resume::Step;
        self.drop_host_break_from_the_stop();
        Ok(())
    }
}

/// The FPU registers, or `None` for a CPU without an FPU.
fn fpu_state(cpu: &M68kCpu) -> Option<FpuState> {
    if cpu.has_fpu() { cpu.fpu_state() } else { None }
}

impl Breakpoints for Debugger<'_> {
    #[inline(always)]
    fn support_sw_breakpoint(&mut self) -> Option<SwBreakpointOps<'_, Self>> {
        Some(self)
    }
}

impl SwBreakpoint for Debugger<'_> {
    fn add_sw_breakpoint(&mut self, addr: u32, _kind: usize) -> TargetResult<bool, Self> {
        if let Err(at) = self.breakpoints.binary_search(&addr) {
            self.breakpoints.insert(at, addr);
        }
        Ok(true)
    }

    fn remove_sw_breakpoint(&mut self, addr: u32, _kind: usize) -> TargetResult<bool, Self> {
        match self.breakpoints.binary_search(&addr) {
            Ok(at) => {
                self.breakpoints.remove(at);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }
}

impl SectionOffsets for Debugger<'_> {
    fn get_section_offsets(&mut self) -> Result<Offsets<u32>, Self::Error> {
        let offsets = self
            .offsets
            .expect("support_section_offsets offers this only when the offsets are known");
        Ok(Offsets::Sections {
            text: offsets.text,
            data: offsets.data,
            bss: offsets.bss,
        })
    }
}

impl MonitorCmd for Debugger<'_> {
    /// gdb's `monitor` commands.
    ///
    /// `monitor segments` lists the address of every hunk: `qOffsets`
    /// covers one code, one data and one BSS hunk of the program, and no
    /// libraries loaded from disk, which are also 68k code that
    /// breakpoints can be set in.
    fn handle_monitor_cmd(
        &mut self,
        cmd: &[u8],
        mut out: ConsoleOutput<'_>,
    ) -> Result<(), Self::Error> {
        match std::str::from_utf8(cmd).unwrap_or("?").trim() {
            "segments" => {
                let line = |out: &mut ConsoleOutput<'_>, what: &str, segment: Segment| {
                    outputln!(
                        out,
                        "  {what:<5} 0x{:08x}  {} bytes",
                        segment.address,
                        segment.size
                    );
                };
                if !self.program.is_empty() {
                    outputln!(out, "program:");
                }
                for &(kind, segment) in self.program {
                    let kind = match kind {
                        HunkKind::Code => "code",
                        HunkKind::Data => "data",
                        HunkKind::Bss => "bss",
                    };
                    line(&mut out, kind, segment);
                }
                for (name, segments) in self.runtime.loaded_library_segments() {
                    outputln!(out, "{name}:");
                    for (n, (address, size)) in segments.into_iter().enumerate() {
                        line(&mut out, &format!("{n}"), Segment { address, size });
                    }
                }
            }
            "" | "help" => {
                outputln!(
                    out,
                    "monitor segments -- where the hunks of the program and of each \
                     library loaded from disk are"
                );
            }
            other => outputln!(out, "unknown monitor command '{other}': try 'monitor help'"),
        }
        Ok(())
    }
}

/// The connection to gdb. gdbstub writes a packet one byte at a time and
/// then flushes it; the bytes are collected and sent in one write, not
/// one TCP segment each. Bytes read before the session started are kept
/// for it: see [`GdbConnection::if_connected`].
struct GdbConnection {
    stream: TcpStream,
    unsent: Vec<u8>,
    read_ahead: VecDeque<u8>,
}

impl GdbConnection {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            unsent: Vec::new(),
            read_ahead: VecDeque::new(),
        }
    }

    /// `stream` as a connection if its peer still has it open, `None` if
    /// the peer has closed it.
    ///
    /// A closed connection reads as end of file only after the bytes
    /// the peer sent before closing, and gdb always sends some. So this
    /// reads what has arrived, and keeps it for the session.
    fn if_connected(stream: TcpStream) -> Option<Self> {
        stream.set_nonblocking(true).ok()?;
        let mut read_ahead = VecDeque::new();
        let mut buffer = [0; 512];
        let connected = loop {
            match (&stream).read(&mut buffer) {
                Ok(0) => break false,
                Ok(read) => read_ahead.extend(&buffer[..read]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break true,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break false,
            }
        };
        stream.set_nonblocking(false).ok()?;
        // gdb sends one packet and waits for its reply, resending it every
        // two seconds while it has no `+`: keep the last copy only. A `$`
        // within a packet is escaped.
        if let Some(last) = read_ahead.iter().rposition(|&byte| byte == b'$') {
            read_ahead.drain(..last);
        }
        let mut connection = Self::new(stream);
        connection.read_ahead = read_ahead;
        connected.then_some(connection)
    }
}

impl Connection for GdbConnection {
    type Error = std::io::Error;

    fn write(&mut self, byte: u8) -> std::io::Result<()> {
        // A packet's acknowledgment goes out at once: gdbstub flushes it
        // with the reply, which for `c` or `s` waits for the guest to stop,
        // and gdb in acknowledgment mode resends a packet it has no `+`
        // for after two seconds.
        if byte == b'+' && self.unsent.is_empty() {
            return Write::write_all(&mut self.stream, b"+");
        }
        self.unsent.push(byte);
        Ok(())
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.unsent.extend_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Write::write_all(&mut self.stream, &self.unsent)?;
        self.unsent.clear();
        Write::flush(&mut self.stream)
    }

    fn on_session_start(&mut self) -> std::io::Result<()> {
        Connection::on_session_start(&mut self.stream)
    }
}

impl ConnectionExt for GdbConnection {
    fn read(&mut self) -> Result<u8, Self::Error> {
        match self.read_ahead.pop_front() {
            Some(byte) => Ok(byte),
            None => ConnectionExt::read(&mut self.stream),
        }
    }

    fn peek(&mut self) -> Result<Option<u8>, Self::Error> {
        match self.read_ahead.front() {
            Some(&byte) => Ok(Some(byte)),
            None => ConnectionExt::peek(&mut self.stream),
        }
    }
}

impl Drop for GdbConnection {
    /// gdbstub does not flush its reply to a kill packet.
    fn drop(&mut self) {
        let _ = Connection::flush(self);
    }
}

/// [`Debugger`]'s implementation of `gdbstub`'s blocking event loop.
struct EventLoop<'a>(PhantomData<&'a mut ()>);

impl<'a> BlockingEventLoop for EventLoop<'a> {
    type Target = Debugger<'a>;
    type Connection = GdbConnection;
    type StopReason = SingleThreadStopReason<u32>;

    fn wait_for_stop_reason(
        target: &mut Debugger<'a>,
        conn: &mut GdbConnection,
    ) -> Result<Event<Self::StopReason>, WaitForStopReasonError<&'static str, std::io::Error>> {
        let stopped = target
            .run_until_event(|| {
                let peeked = conn.peek();
                // The peek leaves the socket non-blocking, also when it
                // fails, and the stop reply is written next: with a gdb that
                // is slow to read, the write would fail with `WouldBlock`.
                conn.stream.set_nonblocking(false)?;
                Ok(peeked?.is_some())
            })
            .map_err(WaitForStopReasonError::Connection)?;
        match stopped {
            Some(reason) => Ok(Event::TargetStopped(reason)),
            None => {
                let byte = conn.read().map_err(WaitForStopReasonError::Connection)?;
                Ok(Event::IncomingData(byte))
            }
        }
    }

    /// The guest only runs inside [`Self::wait_for_stop_reason`], so by the
    /// time gdb's interrupt is being handled it is already stopped.
    fn on_interrupt(target: &mut Debugger<'a>) -> Result<Option<Self::StopReason>, &'static str> {
        // Flush the guest's output before gdb prints its prompt.
        let _ = target.out.flush();
        target.hold_host_break();
        target.stopped_by_step = false;
        Ok(Some(SingleThreadStopReason::Signal(Signal::SIGINT)))
    }
}

/// Parses `--gdbserver`'s argument: `PORT` or `:PORT` listens on the
/// loopback interface, `ADDR:PORT` (`0.0.0.0:2345`, `[::1]:2345`,
/// `localhost:2345`) on the given one; a host name resolves to its
/// first IPv4 address, or its first address if it has none. Anyone who
/// can reach the port can read and write the guest's memory and
/// registers, so other interfaces must be requested explicitly.
pub fn parse_listen_address(arg: &str) -> Result<SocketAddr, String> {
    // `:PORT` as well as `PORT`, as gdb's `target remote :PORT` has it.
    if let Ok(port) = arg.strip_prefix(':').unwrap_or(arg).parse::<u16>() {
        return Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }
    // A host name can resolve to several addresses, and the listener
    // binds one. Prefer IPv4: `localhost` often resolves to `::1` first,
    // while gdb's `target remote :PORT` connects to 127.0.0.1.
    let addresses: Vec<SocketAddr> = arg
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    addresses
        .iter()
        .find(|address| address.is_ipv4())
        .or(addresses.first())
        .copied()
        .ok_or_else(|| format!("'{arg}' is not a port or an address:port to listen on"))
}

/// When the program starts under `--gdbserver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// After gdb has connected, so that it can set breakpoints first.
    WithGdb,
    /// Immediately (`--gdbserver-nowait`). gdb can attach at any time,
    /// and the program waits for it only when the run fails.
    AtOnce,
}

/// The program as it was loaded, for the symbols gdb is given.
pub struct LoadedProgram<'a> {
    pub file: &'a HunkFile,
    pub load: &'a LoadResult,
    /// The link map written beside the program, if it has one: where each
    /// module's data and BSS are, for variables no symbol places.
    pub link_map: Option<&'a volamos_core::linkmap::LinkMap>,
    /// A line for the user about the map, said once gdb can be told where to
    /// connect: that it is used, or why it is not.
    pub link_map_note: Option<String>,
}

/// Runs the guest program under gdb's control, listening on `listen` (port
/// `0` picks a free one). `limits` are the run's limits, which stay in
/// effect.
///
/// With [`Start::WithGdb`] the program waits for one connection before
/// anything executes, and serves it until the program ends or gdb
/// disconnects; after a detach the program runs to completion
/// undebugged. With [`Start::AtOnce`] the program runs and gdb can attach
/// and detach repeatedly: see [`run_unattended`].
///
/// The inner result is what [`Runtime::run`] would have returned. The
/// outer error is the debugger's, as a message for the user: no
/// connection, a connection lost while the program waited for gdb, or
/// gdb killing the program.
pub fn serve(
    runtime: &mut Runtime<M68kCpu>,
    out: &mut dyn Write,
    trace: &mut dyn FnMut(&TraceEvent),
    listen: SocketAddr,
    start: Start,
    limits: &RunLimits,
    program: Option<LoadedProgram<'_>>,
) -> Result<Result<i32, RuntimeError>, String> {
    let link_map = program.as_ref().and_then(|p| p.link_map);
    let link_map_note = program.as_ref().and_then(|p| p.link_map_note.clone());
    let program = program.map(|p| (p.file, p.load));
    let listener = TcpListener::bind(listen)
        .map_err(|e| format!("--gdbserver: couldn't listen on {listen}: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("--gdbserver: {e}"))?;
    let layout = Layout {
        offsets: program.and_then(|(file, load)| ProgramOffsets::new(file, load)),
        program: program
            .map(|(file, load)| program_segments(file, load))
            .unwrap_or_default(),
        located: program,
        symbols: program
            .map(|(file, load)| {
                debugelf::build_all(
                    file,
                    &|name| {
                        runtime
                            .host_path_for(name)
                            .map_or_else(|| name.to_string(), |p| p.to_string_lossy().into_owned())
                    },
                    link_map,
                )
                .into_iter()
                // A hunk with no load address was not loaded, and has no
                // symbols to give gdb.
                .filter_map(|f| {
                    let role = if f.is_program {
                        Role::Program
                    } else {
                        Role::Library(load.hunk_addrs.get(f.hunk).copied()?)
                    };
                    Some(SymbolFile {
                        path: f.path,
                        elf: f.elf,
                        role,
                    })
                })
                .collect()
            })
            .unwrap_or_default(),
    };
    match start {
        Start::WithGdb => {
            eprintln!("volamos: gdbserver: waiting for gdb on {addr}");
            if let Some(note) = &link_map_note {
                eprintln!("{note}");
            }
            // A connection that is not gdb's (a port scan, a health
            // check) is closed, and the wait continues. A host Ctrl-C
            // ends it during the check of a connection too.
            let stream = loop {
                let stream = accept(&listener)?;
                if let Some(stream) = starts_like_gdb(stream, host_break_pending) {
                    break stream;
                }
                if host_break_pending() {
                    return Err(INTERRUPTED.to_string());
                }
            };
            drop(listener);
            let gdb = GdbConnection::new(stream);
            match session(runtime, out, trace, gdb, None, &layout).result() {
                ControlFlow::Break(result) => result,
                ControlFlow::Continue(Err(e)) => Err(format!("--gdbserver: {e}")),
                // gdb detached: the program runs to completion.
                ControlFlow::Continue(Ok(_)) => Ok(runtime.run(out, Some(trace))),
            }
        }
        Start::AtOnce => {
            // The attach flag replaces the run's stop flag. There is none
            // to lose: `--timeout` is refused with `--gdbserver`.
            debug_assert!(limits.stop.is_none());
            eprintln!("volamos: gdbserver: listening on {addr}");
            if let Some(note) = &link_map_note {
                eprintln!("{note}");
            }
            let listener = Listener::start(listener)?;
            // The error of a failed run that is waiting for gdb.
            let mut failure = None;
            loop {
                // The connection to serve, and the result of the run if it
                // has ended.
                let (gdb, ended) = match failure.take() {
                    None => match run_unattended(runtime, out, trace, &listener, limits) {
                        Unattended::Ended(result) => return Ok(result),
                        // The stop for an attach can land on a runtime
                        // stub, which is hidden from the debugger.
                        Unattended::Attached(gdb) => match leave_stub(runtime, out, trace) {
                            None => (gdb, None),
                            // The program exited there: the session
                            // reports the exit to gdb.
                            Some(Ok(code)) => (gdb, Some(Ok(code))),
                            Some(Err(error)) => {
                                eprintln!("volamos: gdbserver: {error}");
                                rewind_to_failure(runtime, &error);
                                (gdb, Some(Err(error)))
                            }
                        },
                        Unattended::Failed(error) => {
                            eprintln!("volamos: gdbserver: {error}");
                            rewind_to_failure(runtime, &error);
                            // Discard a Ctrl-C that the guest did not
                            // receive before it failed: only one typed
                            // during the wait for gdb ends the wait.
                            take_pending_host_break();
                            failure = Some(error);
                            continue;
                        }
                    },
                    Some(error) => {
                        eprintln!("volamos: gdbserver: waiting for gdb on {addr}");
                        match listener.wait() {
                            Some(gdb) => (gdb, Some(Err(error))),
                            // Interrupted by a host Ctrl-C.
                            None => return Ok(Err(error)),
                        }
                    }
                };
                let mut end = session(runtime, out, trace, gdb, ended, &layout);
                listener.session_over();
                // A lost connection on a failed run: keep the failure
                // and wait for gdb again. Only a detach, a kill or a
                // continue ends the run. `--max-instructions` is not a
                // failure to inspect.
                if end.lost_before_gdb_ended_a_failed_run() {
                    failure = end.ended.take().and_then(Result::err);
                    continue;
                }
                match end.result() {
                    ControlFlow::Break(result) => return result,
                    // A lost connection on a running program: it
                    // continues, and gdb can attach again.
                    ControlFlow::Continue(Err(e)) => {
                        eprintln!("volamos: gdbserver: {e}: the program runs on");
                    }
                    // gdb detached.
                    ControlFlow::Continue(Ok(_)) => {}
                }
            }
        }
    }
}

/// The program's load addresses, reported to gdb in every session.
struct Layout<'a> {
    offsets: Option<ProgramOffsets>,
    program: Vec<(HunkKind, Segment)>,
    /// The program and where it was loaded, to name the source line of a
    /// sanitizer violation. None when it was loaded through `LoadSeg`.
    located: Option<(&'a HunkFile, &'a LoadResult)>,
    /// The program's debug information as ELF files, for gdb to fetch: see
    /// [`volamos_core::debugelf`]. None when the program has no line
    /// information, or was loaded through `LoadSeg`.
    symbols: Vec<SymbolFile>,
}

/// A file of debug information.
struct SymbolFile {
    path: String,
    elf: Vec<u8>,
    role: Role,
}

/// What gdb is to do with a file of debug information.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The first hunk's: the program's file, moved by `qOffsets`.
    Program,
    /// Another hunk's: a library, loaded at the address of the hunk.
    Library(u32),
}

/// Serves one gdb connection, with the guest stopped. `ended` is the
/// result of a run that has already ended: the error of a failed run,
/// for gdb to inspect, or the exit code to report.
fn session(
    runtime: &mut Runtime<M68kCpu>,
    out: &mut dyn Write,
    trace: &mut dyn FnMut(&TraceEvent),
    gdb: GdbConnection,
    ended: Option<Result<i32, RuntimeError>>,
    layout: &Layout<'_>,
) -> SessionEnd {
    // A Ctrl-C sent to the running program before gdb stopped it is held
    // for it. A run that has ended has no program left to deliver it to.
    let host_break_at_stop = take_pending_host_break() && ended.is_none();
    let mut debugger = Debugger {
        runtime,
        out,
        trace,
        offsets: layout.offsets,
        symbols: &layout.symbols,
        symbols_open: vec![0; layout.symbols.len()],
        program: &layout.program,
        located: layout.located,
        breakpoints: Vec::new(),
        resume: Resume::Continue,
        ended,
        host_break_at_stop,
        stopped_by_step: false,
        resumed_after_failure: false,
    };
    let disconnect = GdbStub::new(gdb)
        .run_blocking::<EventLoop<'_>>(&mut debugger)
        .map_err(|e| e.to_string());
    // A detach resumes the program too.
    debugger.drop_host_break_from_the_stop();
    SessionEnd {
        disconnect,
        ended: debugger.ended,
        resumed_after_failure: debugger.resumed_after_failure,
    }
}

/// How a gdb session ended.
struct SessionEnd {
    disconnect: Result<DisconnectReason, String>,
    /// The result of the run, if it ended during the session or had
    /// failed before it.
    ended: Option<Result<i32, RuntimeError>>,
    /// gdb resumed a run that had failed, which ends the run.
    resumed_after_failure: bool,
}

impl SessionEnd {
    /// The result of [`serve`] if the session decided it: the run has
    /// ended and keeps its result, or gdb killed a running program.
    /// Otherwise how gdb disconnected from the running program, for the
    /// caller to act on. Both [`Start`] modes share this rule.
    fn result(
        self,
    ) -> ControlFlow<Result<Result<i32, RuntimeError>, String>, Result<DisconnectReason, String>>
    {
        match (self.disconnect, self.ended) {
            (_, Some(result)) => ControlFlow::Break(Ok(result)),
            (Ok(DisconnectReason::Kill), None) => {
                ControlFlow::Break(Err("--gdbserver: killed by the debugger".to_string()))
            }
            (disconnect, None) => ControlFlow::Continue(disconnect),
        }
    }

    /// Whether the connection was lost while gdb was inspecting a failed
    /// run, before it detached, killed or resumed it.
    fn lost_before_gdb_ended_a_failed_run(&self) -> bool {
        self.disconnect.is_err()
            && !self.resumed_after_failure
            && matches!(&self.ended, Some(Err(error))
                if !matches!(error, RuntimeError::LimitReached { .. }))
    }
}

/// Steps the guest off a runtime stub, where a stop for an attach can
/// land. `None` if the guest was not on a stub, or is past it now;
/// otherwise the result of the run, which ended there.
fn leave_stub(
    runtime: &mut Runtime<M68kCpu>,
    out: &mut dyn Write,
    trace: &mut dyn FnMut(&TraceEvent),
) -> Option<Result<i32, RuntimeError>> {
    if !is_runtime_stub(runtime.cpu().pc()) {
        return None;
    }
    // A budget of 0 runs the stub's trap and no guest instruction.
    let mut limits = DebugLimits {
        breakpoints: &[],
        budget: 0,
        deadline: None,
    };
    match runtime.run_debug(out, Some(trace), &mut limits) {
        Ok(DebugStop::Exited(code)) => Some(Ok(code)),
        Ok(DebugStop::Violation(_)) => unreachable!(
            "a budget of 0 runs only the stub's trap, whose sites are dropped, \
             and the undebugged run before it queued none"
        ),
        Ok(_) => None,
        Err(error) => Some(Err(error)),
    }
}

/// Accepts gdb's connections on a thread while the program runs, for
/// [`Start::AtOnce`].
struct Listener {
    /// Set while a connection is pending. Installed as
    /// [`RunLimits::stop`], the flag of the `--timeout` watchdog, which
    /// the CPU checks between batches.
    attach: Arc<AtomicBool>,
    /// The pending connection and the session state, with a condition
    /// variable signalled when either changes.
    shared: Arc<(Mutex<ListenerState>, Condvar)>,
    thread: std::thread::JoinHandle<()>,
}

#[derive(Default)]
struct ListenerState {
    /// A connection from gdb waiting to be served. At most one, and a
    /// newer one replaces it. The attach flag is set while this is
    /// `Some`.
    pending: Option<TcpStream>,
    /// A session is in progress. New connections are refused: one gdb
    /// at a time.
    serving: bool,
    /// The arrival number of the newest connection made pending. The
    /// checks of [`offer_connection`] run in parallel and can finish out
    /// of order, and an older connection must not replace a newer one.
    newest: u64,
}

impl Listener {
    fn start(listener: TcpListener) -> Result<Self, String> {
        let attach = Arc::new(AtomicBool::new(false));
        let shared = Arc::new((Mutex::new(ListenerState::default()), Condvar::new()));
        let (flag, state) = (Arc::clone(&attach), Arc::clone(&shared));
        let thread = std::thread::Builder::new()
            .name("volamos-gdbserver".to_string())
            .spawn(move || accept_connections(&listener, flag, state))
            .map_err(|e| format!("--gdbserver: couldn't start the listener thread: {e}"))?;
        Ok(Self {
            attach,
            shared,
            thread,
        })
    }

    fn state(&self) -> MutexGuard<'_, ListenerState> {
        self.shared.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the pending connection, if any, and starts its session.
    /// Clears the attach flag.
    ///
    /// A connection whose peer has closed it is dropped: gdb gives up
    /// after its own timeout when the guest is blocked in a library call
    /// for longer, and the program should not stop for it.
    fn take(&self) -> Option<GdbConnection> {
        let mut state = self.state();
        self.attach.store(false, Ordering::Relaxed);
        let gdb = state.pending.take().and_then(GdbConnection::if_connected);
        state.serving = gdb.is_some();
        gdb
    }

    /// Blocks until a connection is pending, then takes it like
    /// [`Self::take`]. `None` on a host Ctrl-C, or if the listener
    /// thread has died.
    fn wait(&self) -> Option<GdbConnection> {
        loop {
            if let Some(gdb) = self.take() {
                return Some(gdb);
            }
            if host_break_pending() {
                return None;
            }
            if self.thread.is_finished() {
                eprintln!("volamos: gdbserver: the listener thread died: gdb cannot connect");
                return None;
            }
            let state = self.state();
            let _ = self
                .shared
                .1
                .wait_timeout_while(state, POLL_INTERVAL, |state| state.pending.is_none());
        }
    }

    /// Ends the session, so that the next connection is accepted.
    fn session_over(&self) {
        self.state().serving = false;
        self.shared.1.notify_all();
    }
}

/// The listener thread: accepts connections and hands each to a thread
/// of its own ([`offer_connection`]), so that a slow or silent client
/// does not delay the next one.
fn accept_connections(
    listener: &TcpListener,
    attach: Arc<AtomicBool>,
    shared: Arc<(Mutex<ListenerState>, Condvar)>,
) {
    // The kind of the last accept error reported, to report a persistent
    // error once.
    let mut reported = None;
    // The number of connections being checked.
    let offers = Arc::new(AtomicUsize::new(0));
    let mut arrivals = 0;
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            // A client that disconnected before the accept, or a signal:
            // not a socket error.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            // Most likely a transient lack of file descriptors: retry.
            Err(e) => {
                if reported != Some(e.kind()) {
                    eprintln!("volamos: gdbserver: couldn't accept a connection: {e}");
                    reported = Some(e.kind());
                }
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
        };
        reported = None;
        arrivals += 1;
        let arrival = arrivals;
        // Bounds the threads a connection flood can create: beyond the
        // limit a connection is closed unchecked.
        if offers.fetch_add(1, Ordering::Relaxed) >= MAX_OFFERS {
            offers.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let (attach, shared) = (Arc::clone(&attach), Arc::clone(&shared));
        let in_flight = Arc::clone(&offers);
        let spawned = std::thread::Builder::new()
            .name("volamos-gdbserver-client".to_string())
            .spawn(move || {
                offer_connection(stream, arrival, &attach, &shared);
                in_flight.fetch_sub(1, Ordering::Relaxed);
            });
        // The stream was dropped with the closure, which closed it.
        if spawned.is_err() {
            offers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Makes `stream`, the `arrival`th connection, the pending connection if
/// it is gdb's, and drops it otherwise. Runs on a thread per connection.
fn offer_connection(
    stream: TcpStream,
    arrival: u64,
    attach: &AtomicBool,
    shared: &(Mutex<ListenerState>, Condvar),
) {
    let Some(stream) = starts_like_gdb(stream, || false) else {
        return;
    };
    // A session can be ending at this moment: gdb receives the reply to
    // `detach` just before the program's thread ends the session, and
    // may reconnect immediately. Wait briefly before refusing.
    let state = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut state, _) = shared
        .1
        .wait_timeout_while(state, BUSY_GRACE, |state| state.serving)
        .unwrap_or_else(PoisonError::into_inner);
    if state.serving {
        // Refused: dropping the stream closes it.
        return;
    }
    // A connection older than the pending one, whose check finished
    // later, is dropped.
    if arrival < state.newest {
        return;
    }
    // Replaces a connection that is still pending: the guest may be
    // blocked in a library call for longer than gdb waits for an answer,
    // and the newest connection is the one most likely still open.
    state.newest = arrival;
    state.pending = Some(stream);
    attach.store(true, Ordering::Relaxed);
    shared.1.notify_all();
}

/// `stream` if its peer starts the way gdb does: within
/// [`FIRST_BYTE_TIMEOUT`], with an acknowledgement (`+`), a packet (`$`)
/// or an interrupt (0x03). Anything else is dropped: a port scan, a
/// health check, an HTTP client.
///
/// The wait polls `interrupted`, and gives up when it returns true.
fn starts_like_gdb(stream: TcpStream, interrupted: impl Fn() -> bool) -> Option<TcpStream> {
    stream.set_read_timeout(Some(POLL_INTERVAL)).ok()?;
    let deadline = Instant::now() + FIRST_BYTE_TIMEOUT;
    let mut first = [0];
    let is_gdb = loop {
        match stream.peek(&mut first) {
            Ok(1) => break matches!(first[0], b'+' | b'$' | 0x03),
            // The read timed out: no byte yet.
            Err(e)
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                    && Instant::now() < deadline
                    && !interrupted() => {}
            // Closed, failed, or out of time.
            _ => break false,
        }
    };
    stream.set_read_timeout(None).ok()?;
    is_gdb.then_some(stream)
}

/// The outcome of a run with no debugger attached.
enum Unattended {
    /// The run ended, with the result of [`Runtime::run`].
    Ended(Result<i32, RuntimeError>),
    /// gdb connected, and the program stopped for it between two
    /// instructions.
    Attached(GdbConnection),
    /// The run failed with an error that gdb can inspect: the registers
    /// and memory are in the state of the failure.
    Failed(RuntimeError),
}

/// Runs the program with no debugger through [`Runtime::run`], with the
/// JIT if enabled, until it ends, gdb connects, or the run fails.
/// `--max-instructions` is not a failure to inspect: it ends the run as
/// it does without a debugger.
///
/// A guest blocked inside a library call stops for gdb when the call
/// returns. Only this runtime gets the attach flag: a `System()` child
/// runs with the original limits and cannot be debugged, so the program
/// stops for gdb after the child has exited.
fn run_unattended(
    runtime: &mut Runtime<M68kCpu>,
    out: &mut dyn Write,
    trace: &mut dyn FnMut(&TraceEvent),
    listener: &Listener,
    limits: &RunLimits,
) -> Unattended {
    loop {
        // A connection accepted after this check sets the flag again
        // and stops the run below at its first check.
        if let Some(stream) = listener.take() {
            return Unattended::Attached(stream);
        }

        runtime.set_run_limits(RunLimits {
            stop: Some(Arc::clone(&listener.attach)),
            ..limits.clone()
        });
        let result = runtime.run(out, Some(trace));
        runtime.set_run_limits(limits.clone());
        let _ = out.flush();

        return match result {
            Ok(code) => Unattended::Ended(Ok(code)),
            Err(RuntimeError::LimitReached {
                kind: LimitKind::Stopped,
                ..
            }) => continue,
            Err(
                error @ RuntimeError::LimitReached {
                    kind: LimitKind::Instructions,
                    ..
                },
            ) => Unattended::Ended(Err(error)),
            Err(error) => Unattended::Failed(error),
        };
    }
}

/// Puts the program counter where gdb should be shown a run that ended in
/// `error`: the CPU has moved past an instruction it could not execute,
/// or past the trap of a library call that failed, and gdb is shown the
/// instruction itself, as for a signal raised by one.
fn rewind_to_failure(runtime: &mut Runtime<M68kCpu>, error: &RuntimeError) {
    let pc = runtime.failure_pc(error);
    runtime.cpu_mut().set_pc(pc);
}

/// Runs the guest, undebugged, up to the instruction at `address`: for
/// guest code the runtime runs before the program's first instruction.
/// `None` when it got there, otherwise the result of the run that ended
/// before it.
pub fn run_to(
    runtime: &mut Runtime<M68kCpu>,
    out: &mut dyn Write,
    trace: &mut dyn FnMut(&TraceEvent),
    address: u32,
) -> Option<Result<i32, RuntimeError>> {
    loop {
        let mut limits = DebugLimits {
            breakpoints: &[address],
            budget: u64::MAX,
            deadline: None,
        };
        match runtime.run_debug(out, Some(trace), &mut limits) {
            Ok(DebugStop::Breakpoint { .. }) => {
                // A debugger's breakpoint at this address must still stop.
                runtime.forget_breakpoint_stop();
                return None;
            }
            Ok(DebugStop::BudgetExhausted) => {}
            // In the code that runs before the program's, which gdb has not
            // attached to yet: said, and the run goes on.
            Ok(DebugStop::Violation(violation)) => print_violation(&violation, None),
            Ok(DebugStop::Exited(code)) => return Some(Ok(code)),
            Err(error) => return Some(Err(error)),
        }
    }
}

/// Waits for gdb to connect.
///
/// Polls instead of blocking, to notice a host Ctrl-C: the host break
/// handler turns the first one into a pending break signal for the
/// guest, which does not interrupt a blocking `accept`. No guest is
/// running yet, so it means "stop waiting"; left pending, it would be
/// delivered at the guest's first library call.
fn accept(listener: &TcpListener) -> Result<TcpStream, String> {
    let failed = |e| format!("--gdbserver: couldn't accept a connection: {e}");
    listener.set_nonblocking(true).map_err(failed)?;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).map_err(failed)?;
                return Ok(stream);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if host_break_pending() {
                    return Err(INTERRUPTED.to_string());
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(e) => return Err(failed(e)),
        }
    }
}

/// The first descriptor host I/O hands out: file *n* of the debug
/// information is `SYMBOLS_FD + n`.
const SYMBOLS_FD: u32 = 7;

impl Debugger<'_> {
    /// The first hunk's debug information, which `qXfer:exec-file:read` names
    /// as the program's file: gdb relocates it with `qOffsets`, as it does the
    /// program's own symbols, so the user gives gdb no file.
    fn program_file(&self) -> Option<&SymbolFile> {
        self.symbols.iter().find(|f| f.role == Role::Program)
    }

    /// The debug information behind descriptor `fd`, if it is open.
    fn symbols_file(&self, fd: u32) -> HostIoResult<&[u8], Self> {
        let index = fd.checked_sub(SYMBOLS_FD).map(|i| i as usize);
        index
            .filter(|&i| self.symbols_open.get(i).is_some_and(|&n| n > 0))
            .map(|i| self.symbols[i].elf.as_slice())
            .ok_or(HostIoError::Errno(HostIoErrno::EBADF))
    }

    /// The list of libraries gdb is to load: the files of the hunks after the
    /// first, each with the address its hunk was loaded at (see the
    /// "library-list" of the gdb manual's remote protocol).
    fn library_list(&self) -> String {
        let mut xml = String::from("<library-list version=\"1.0\">\n");
        for (f, at) in self.symbols.iter().filter_map(|f| match f.role {
            Role::Library(at) => Some((f, at)),
            Role::Program => None,
        }) {
            xml.push_str(&format!(
                "<library name=\"{}\"><section address=\"0x{at:x}\"/></library>\n",
                f.path
            ));
        }
        xml.push_str("</library-list>\n");
        xml
    }
}

/// Copies the part of `data` that `offset` and `count` ask for into `buf`.
fn read_range(data: &[u8], offset: u64, count: usize, buf: &mut [u8]) -> usize {
    let from = usize::try_from(offset).unwrap_or(usize::MAX);
    let part = data.get(from..).unwrap_or(&[]);
    let n = part.len().min(count).min(buf.len());
    buf[..n].copy_from_slice(&part[..n]);
    n
}

impl ExecFile for Debugger<'_> {
    fn get_exec_file(
        &self,
        _pid: Option<gdbstub::common::Pid>,
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        let path = self.program_file().map_or("", |f| f.path.as_str());
        Ok(read_range(path.as_bytes(), offset, length, buf))
    }
}

impl Libraries for Debugger<'_> {
    fn get_libraries(
        &self,
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        Ok(read_range(
            self.library_list().as_bytes(),
            offset,
            length,
            buf,
        ))
    }
}

impl HostIo for Debugger<'_> {
    fn support_open(&mut self) -> Option<HostIoOpenOps<'_, Self>> {
        Some(self)
    }

    fn support_close(&mut self) -> Option<HostIoCloseOps<'_, Self>> {
        Some(self)
    }

    fn support_pread(&mut self) -> Option<HostIoPreadOps<'_, Self>> {
        Some(self)
    }

    fn support_fstat(&mut self) -> Option<HostIoFstatOps<'_, Self>> {
        Some(self)
    }
}

impl HostIoOpen for Debugger<'_> {
    fn open(
        &mut self,
        filename: &[u8],
        flags: HostIoOpenFlags,
        _mode: HostIoOpenMode,
    ) -> HostIoResult<u32, Self> {
        // Only the symbols exist, and only to read: gdb opens nothing
        // else.
        let Some(index) = self
            .symbols
            .iter()
            .position(|f| f.path.as_bytes() == filename)
        else {
            return Err(HostIoError::Errno(HostIoErrno::ENOENT));
        };
        let writes = HostIoOpenFlags::O_WRONLY | HostIoOpenFlags::O_RDWR | HostIoOpenFlags::O_CREAT;
        if flags.intersects(writes) {
            return Err(HostIoError::Errno(HostIoErrno::EROFS));
        }
        self.symbols_open[index] += 1;
        Ok(SYMBOLS_FD + index as u32)
    }
}

impl HostIoClose for Debugger<'_> {
    fn close(&mut self, fd: u32) -> HostIoResult<(), Self> {
        self.symbols_file(fd)?;
        self.symbols_open[(fd - SYMBOLS_FD) as usize] -= 1;
        Ok(())
    }
}

impl HostIoPread for Debugger<'_> {
    fn pread(
        &mut self,
        fd: u32,
        count: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> HostIoResult<usize, Self> {
        Ok(read_range(self.symbols_file(fd)?, offset, count, buf))
    }
}

impl HostIoFstat for Debugger<'_> {
    fn fstat(&mut self, fd: u32) -> HostIoResult<HostIoStat, Self> {
        let size = self.symbols_file(fd)?.len() as u64;
        Ok(HostIoStat {
            st_dev: 0,
            st_ino: 0,
            st_mode: HostIoOpenMode::empty(),
            st_nlink: 1,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            st_size: size,
            st_blksize: 4096,
            st_blocks: size.div_ceil(512),
            st_atime: 0,
            st_mtime: 0,
            st_ctime: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_checked_late_does_not_replace_a_newer_one() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut gdbs = Vec::new();
        let mut accepted = Vec::new();
        for _ in 0..2 {
            let mut gdb = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            Write::write_all(&mut gdb, b"+").unwrap();
            accepted.push(listener.accept().unwrap().0);
            gdbs.push(gdb);
        }
        let attach = AtomicBool::new(false);
        let shared = (Mutex::new(ListenerState::default()), Condvar::new());

        let first = accepted.remove(0);
        offer_connection(accepted.remove(0), 2, &attach, &shared);
        offer_connection(first, 1, &attach, &shared);

        let state = shared.0.lock().unwrap();
        let pending = state.pending.as_ref().expect("a pending connection");
        assert_eq!(pending.peer_addr().unwrap(), gdbs[1].local_addr().unwrap());
    }

    #[test]
    fn an_ack_is_sent_at_once_and_a_packet_when_it_is_flushed() {
        use std::io::Read;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut gdb = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut conn = GdbConnection::new(listener.accept().unwrap().0);
        let mut buf = [0u8; 16];

        conn.write(b'+').unwrap();
        assert_eq!(Read::read(&mut gdb, &mut buf[..1]).unwrap(), 1);
        assert_eq!(buf[0], b'+');

        Connection::write_all(&mut conn, b"$OK#9a").unwrap();
        gdb.set_nonblocking(true).unwrap();
        let before_flush = Read::read(&mut gdb, &mut buf).map_err(|e| e.kind());
        assert_eq!(before_flush, Err(ErrorKind::WouldBlock));

        Connection::flush(&mut conn).unwrap();
        gdb.set_nonblocking(false).unwrap();
        let mut received = Vec::new();
        while received.len() < 6 {
            let n = Read::read(&mut gdb, &mut buf).unwrap();
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(received, b"$OK#9a");
    }

    fn serialized(regs: &M68kRegisters) -> Vec<Option<u8>> {
        let mut bytes = Vec::new();
        regs.gdb_serialize(|byte| bytes.push(byte));
        bytes
    }

    /// Test: the `g` packet has gdb's m68k layout: D0-D7, A0-A7, `ps` and
    /// `pc` as 32-bit big-endian values, then 108 bytes of FPU registers,
    /// which are unavailable for a CPU with no FPU.
    #[test]
    fn registers_serialize_in_gdb_m68k_order_with_the_fpu_unavailable() {
        let mut regs = M68kRegisters::default();
        regs.d[0] = 0x0102_0304;
        regs.a[7] = 0x00C0_FFEE;
        regs.sr = 0x2700;
        regs.pc = 0x0001_2340;

        let bytes = serialized(&regs);

        assert_eq!(bytes.len(), INTEGER_REGISTERS_SIZE + FPU_REGISTERS_SIZE);
        assert_eq!(bytes[..4], [Some(1), Some(2), Some(3), Some(4)]);
        assert_eq!(
            bytes[15 * 4..16 * 4],
            [Some(0), Some(0xC0), Some(0xFF), Some(0xEE)]
        );
        assert_eq!(
            bytes[16 * 4..17 * 4],
            [Some(0), Some(0), Some(0x27), Some(0)]
        );
        assert_eq!(
            bytes[17 * 4..18 * 4],
            [Some(0), Some(1), Some(0x23), Some(0x40)]
        );
        assert!(bytes[INTEGER_REGISTERS_SIZE..].iter().all(Option::is_none));
    }

    /// Test: a `G` packet reads back what a `g` packet wrote, FPU
    /// registers included, and a `G` packet with integer registers only is
    /// accepted.
    #[test]
    fn registers_round_trip_through_their_packet_form() {
        let mut regs = M68kRegisters::default();
        for n in 0..8 {
            regs.d[n] = 0x1000_0000 + n as u32;
            regs.a[n] = 0x2000_0000 + n as u32;
        }
        regs.sr = 0x0015;
        regs.pc = 0x0004_0000;
        let mut fpu = FpuState::default();
        fpu.fp[1] = (0x3FFF, 0x8000_0000_0000_0000); // 1.0
        fpu.fp[7] = (0xC000, 0xC000_0000_0000_0000); // -3.0
        fpu.fpcr = 0x10;
        fpu.fpsr = 0x0800_0000;
        fpu.fpiar = 0x0004_0010;
        regs.fpu = Some(fpu);

        let bytes: Vec<u8> = serialized(&regs).into_iter().map(Option::unwrap).collect();
        // 1.0 as the 68881 stores it: exponent, padding, mantissa.
        let fp1 = INTEGER_REGISTERS_SIZE + 12;
        assert_eq!(
            bytes[fp1..fp1 + 12],
            [0x3F, 0xFF, 0, 0, 0x80, 0, 0, 0, 0, 0, 0, 0]
        );

        let mut read_back = M68kRegisters::default();
        assert_eq!(read_back.gdb_deserialize(&bytes), Ok(()));
        assert_eq!(read_back, regs);

        let mut integers_only = M68kRegisters::default();
        assert_eq!(
            integers_only.gdb_deserialize(&bytes[..INTEGER_REGISTERS_SIZE]),
            Ok(())
        );
        assert_eq!(integers_only.pc, regs.pc);
        assert_eq!(integers_only.fpu, None);

        assert_eq!(
            M68kRegisters::default().gdb_deserialize(&bytes[..70]),
            Err(())
        );
    }

    /// Test: register numbers follow gdb's m68k numbering, with 12-byte
    /// FPU data registers.
    #[test]
    fn register_ids_follow_gdb_m68k_numbering() {
        let size = |id| M68kRegId::from_raw_id(id).map(|(reg, size)| (reg, size.unwrap().get()));
        assert_eq!(size(0), Some((M68kRegId::D(0), 4)));
        assert_eq!(size(14), Some((M68kRegId::A(6), 4)));
        assert_eq!(size(16), Some((M68kRegId::Sr, 4)));
        assert_eq!(size(17), Some((M68kRegId::Pc, 4)));
        assert_eq!(size(18), Some((M68kRegId::Fp(0), 12)));
        assert_eq!(size(25), Some((M68kRegId::Fp(7), 12)));
        assert_eq!(size(28), Some((M68kRegId::Fpiar, 4)));
        assert_eq!(size(29), None);
    }

    /// A hunk executable of zero-filled hunks, `(kind, size in longwords)`
    /// each: `0x3E9` code, `0x3EA` data, `0x3EB` BSS.
    fn hunk_file(hunks: &[(u32, u32)]) -> HunkFile {
        let mut bytes = Vec::new();
        let mut long = |v: u32| bytes.extend_from_slice(&v.to_be_bytes());
        long(0x3F3); // HUNK_HEADER
        long(0); // no resident libraries
        long(hunks.len() as u32); // table size
        long(0); // first
        long(hunks.len() as u32 - 1); // last
        for &(_, longs) in hunks {
            long(longs);
        }
        for &(kind, longs) in hunks {
            long(kind);
            long(longs);
            if kind != 0x3EB {
                for _ in 0..longs {
                    long(0);
                }
            }
            long(0x3F2); // HUNK_END
        }
        volamos_core::loader::parse(&bytes).expect("a valid hunk file")
    }

    fn loaded_at(hunk_addrs: &[u32]) -> LoadResult {
        LoadResult {
            entry: hunk_addrs[0],
            hunk_addrs: hunk_addrs.to_vec(),
            end: 0,
        }
    }

    /// Test: a hunk's offset is its load address less the address the
    /// linker gave it, which is the total size of the hunks before it.
    #[test]
    fn offsets_are_load_addresses_less_the_linkers_consecutive_layout() {
        // Linked at 0, 0x40 and 0x60; loaded far apart.
        let file = hunk_file(&[(0x3E9, 0x10), (0x3EA, 8), (0x3EB, 4)]);
        let load = loaded_at(&[0x1_0000, 0x3_0000, 0x5_0000]);

        assert_eq!(
            ProgramOffsets::new(&file, &load),
            Some(ProgramOffsets {
                text: 0x1_0000,
                data: 0x3_0000 - 0x40,
                bss: Some(0x5_0000 - 0x60),
            })
        );
    }

    /// Test: with no data hunk, the BSS offset is reported as the data
    /// offset too, since gdb gives a two-hunk file's second hunk the data
    /// offset; and a file with no code hunk has no offsets to report.
    #[test]
    fn offsets_of_a_file_with_no_data_hunk_and_of_one_with_no_code() {
        let file = hunk_file(&[(0x3E9, 0x10), (0x3EB, 4)]);
        let load = loaded_at(&[0x1_0000, 0x5_0000]);

        assert_eq!(
            ProgramOffsets::new(&file, &load),
            Some(ProgramOffsets {
                text: 0x1_0000,
                data: 0x5_0000 - 0x40,
                bss: Some(0x5_0000 - 0x40),
            })
        );

        // Code only, in more than one hunk: the data offset is the text offset,
        // as gdb ignores the text offset beside a data offset of 0.
        let code_only = hunk_file(&[(0x3E9, 0x10), (0x3E9, 8)]);
        assert_eq!(
            ProgramOffsets::new(&code_only, &loaded_at(&[0x1_0000, 0x1_0010])),
            Some(ProgramOffsets {
                text: 0x1_0000,
                data: 0x1_0000,
                bss: None,
            })
        );

        let data_only = hunk_file(&[(0x3EA, 8)]);
        assert_eq!(
            ProgramOffsets::new(&data_only, &loaded_at(&[0x1_0000])),
            None
        );
    }

    /// Test: a port alone means the loopback interface; another interface
    /// has to be named, and a name that is not an address is refused.
    #[test]
    fn a_listen_address_is_a_port_or_an_address_and_a_port() {
        assert_eq!(
            parse_listen_address("2345"),
            Ok("127.0.0.1:2345".parse().unwrap())
        );
        assert_eq!(
            parse_listen_address(":2345"),
            Ok("127.0.0.1:2345".parse().unwrap())
        );
        assert_eq!(
            parse_listen_address("0.0.0.0:2345"),
            Ok("0.0.0.0:2345".parse().unwrap())
        );
        assert_eq!(
            parse_listen_address("[::1]:0"),
            Ok("[::1]:0".parse().unwrap())
        );
        let localhost = parse_listen_address("localhost:2345").expect("localhost resolves");
        assert!(localhost.ip().is_loopback());
        assert_eq!(localhost.port(), 2345);
        assert!(parse_listen_address("localhost").is_err());
        assert!(parse_listen_address("70000").is_err());
        assert!(parse_listen_address("").is_err());
    }
}
