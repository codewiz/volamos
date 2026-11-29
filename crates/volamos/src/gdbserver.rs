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

use std::io::{ErrorKind, Write};
use std::marker::PhantomData;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::num::NonZeroUsize;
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
use gdbstub::target::ext::monitor_cmd::{ConsoleOutput, MonitorCmd, MonitorCmdOps, outputln};
use gdbstub::target::ext::section_offsets::{Offsets, SectionOffsets, SectionOffsetsOps};
use gdbstub::target::{Target, TargetError, TargetResult};

use volamos_core::backend::M68kCpu;
use volamos_core::cpu::{AddressRegister, Cpu, DataRegister, FpuState};
use volamos_core::dispatch::{DebugLimits, DebugStop, Runtime, RuntimeError, TraceEvent};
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
        Some(Self {
            text: first(HunkKind::Code)?,
            data: first(HunkKind::Data).or(bss).unwrap_or(0),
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
    /// The program's own hunks, for `monitor segments`. Empty when the
    /// program was loaded through `LoadSeg`.
    program: Vec<(HunkKind, Segment)>,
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
}

impl Debugger<'_> {
    /// Runs the guest until it stops, or until gdb sends data (`Ok(None)`,
    /// for the caller to read).
    fn run_until_event(
        &mut self,
        mut gdb_is_sending: impl FnMut() -> std::io::Result<bool>,
    ) -> std::io::Result<Option<SingleThreadStopReason<u32>>> {
        if let Some(Err(error)) = &self.ended {
            // gdb resumed a guest whose run has failed.
            return Ok(Some(SingleThreadStopReason::Terminated(signal_for(error))));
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
                Ok(DebugStop::Exited(code)) => {
                    self.ended = Some(Ok(code));
                    // The protocol carries only the low byte of the exit
                    // code, like a shell.
                    SingleThreadStopReason::Exited(code as u8)
                }
                Err(error) => {
                    eprintln!("volamos: gdbserver: {error}");
                    // The program counter is past the faulting instruction,
                    // or past the trap of a failed library call. Rewind
                    // it, so that gdb shows the instruction itself.
                    let pc = self.runtime.failure_pc(&error);
                    self.runtime.cpu_mut().set_pc(pc);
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
                for &(kind, segment) in &self.program {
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
/// one TCP segment each.
struct GdbConnection {
    stream: TcpStream,
    unsent: Vec<u8>,
}

impl GdbConnection {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            unsent: Vec::new(),
        }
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
    fn read(&mut self) -> std::io::Result<u8> {
        ConnectionExt::read(&mut self.stream)
    }

    fn peek(&mut self) -> std::io::Result<Option<u8>> {
        ConnectionExt::peek(&mut self.stream)
    }
}

impl Drop for GdbConnection {
    /// gdbstub leaves the acknowledgment of a kill packet unflushed.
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
/// can reach the port can read and write the
/// guest's memory and registers, so other interfaces must be requested
/// explicitly.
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

/// Runs the guest program under gdb's control: listens on `listen` (port
/// `0` picks a free one), waits for one connection before anything
/// executes, and serves it until the program ends or gdb disconnects.
///
/// The inner result is what [`Runtime::run`] would have returned: after
/// a detach the program runs to completion undebugged. The outer error
/// is the debugger's, as a message for the user: no connection, a lost
/// connection, or gdb killing the program.
pub fn serve(
    runtime: &mut Runtime<M68kCpu>,
    out: &mut dyn Write,
    trace: &mut dyn FnMut(&TraceEvent),
    listen: SocketAddr,
    program: Option<(&HunkFile, &LoadResult)>,
) -> Result<Result<i32, RuntimeError>, String> {
    let listener = TcpListener::bind(listen)
        .map_err(|e| format!("--gdbserver: couldn't listen on {listen}: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("--gdbserver: {e}"))?;
    eprintln!("volamos: gdbserver: waiting for gdb on {addr}");
    let stream = accept(&listener)?;
    drop(listener);

    let mut debugger = Debugger {
        runtime,
        out,
        trace,
        offsets: program.and_then(|(file, load)| ProgramOffsets::new(file, load)),
        program: program
            .map(|(file, load)| program_segments(file, load))
            .unwrap_or_default(),
        breakpoints: Vec::new(),
        resume: Resume::Continue,
        ended: None,
        host_break_at_stop: false,
        stopped_by_step: false,
    };
    let disconnect =
        GdbStub::new(GdbConnection::new(stream)).run_blocking::<EventLoop<'_>>(&mut debugger);
    // A detach resumes the program too.
    debugger.drop_host_break_from_the_stop();
    let Debugger {
        runtime,
        out,
        trace,
        ended,
        ..
    } = debugger;

    match (disconnect, ended) {
        // The run has ended, so its result stands even if the
        // connection was lost before gdb received the exit.
        (_, Some(result)) => Ok(result),
        (Err(e), None) => Err(format!("--gdbserver: {e}")),
        (Ok(DisconnectReason::Kill), None) => {
            Err("--gdbserver: killed by the debugger".to_string())
        }
        (Ok(_), None) => Ok(runtime.run(out, Some(trace))),
    }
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
                    return Err("--gdbserver: interrupted while waiting for gdb".to_string());
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(e) => return Err(failed(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
