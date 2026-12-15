//! `tc_Launch` the way exec's dispatcher calls it (issue #615).
//!
//! `ixemul.library` delivers its signals from `tc_Launch`: at `OpenLibrary`
//! time it sets `tc_Launch` to its `launch_glue` and `TF_LAUNCH` in
//! `tc_Flags`, and `sig_launch()` then runs, on the task that is getting the
//! CPU, every time exec switches to it. To deliver a signal `sig_launch()`
//! does not return the way a subroutine does: it builds a signal frame on
//! the task's stack and leaves through exec's own context-restore routine
//! (`ex_LaunchPoint`), or by an `RTE` of its own. Until this module,
//! volamos called `tc_Launch` as an ordinary subroutine and restored the
//! task's registers when it returned (`crate::dispatch`'s
//! `commit_task_switch`, issue #237, which is what newlib's per-task `errno`
//! and thread-local storage need), so whatever `sig_launch()` set up was
//! thrown away and a `SIGCHLD` handler never ran.
//!
//! # What real exec does
//!
//! Measured on Kickstart 3.1 (40.68) in Copperline, an A4000 (68040) and an
//! A1200 (68020, no FPU), with a probe that sets its own `tc_Launch` and
//! `TF_LAUNCH` and `Delay()`s (see issue #615's measurements):
//!
//! - `tc_Launch` is entered in supervisor mode. `USP` is still the
//!   *outgoing* task's.
//! - `A3` is the incoming task, `A4` is `ex_LaunchPoint` (ExecBase +560, the
//!   routine that restores a task's context), `A5` is the `tc_Launch`
//!   address.
//! - The supervisor stack starts with two return addresses, from a
//!   `jsr (a5)` made by a subroutine that a `bsr.s` called: `ixemul`'s
//!   `launch_glue` backs the stack up "by two `jsr`'s, which is 8".
//! - When `tc_Launch` returns, exec does `movea.l 54(a3),a5` (`tc_SPReg`)
//!   and `jmp (a4)`. `ex_LaunchPoint` restores the context saved at `A5`
//!   and does an `RTE`.
//! - That context frame, at `tc_SPReg` of a task that is not running, is
//!   `[PC.l][SR.w][D0-D7, A0-A6]` (66 bytes) on the 68020, and the same
//!   with an FPU save frame in front on the 68040 (a task that has not used
//!   the FPU has the null frame, four zero bytes). `USP` becomes the address
//!   after the frame.
//!
//! # What this does
//!
//! For a task whose `tc_Flags` has `TF_LAUNCH` and whose `tc_Launch` is not
//! NULL, [`enter_tc_launch`] writes that frame onto the task's stack from the
//! registers the task is being resumed with, points `tc_SPReg` at it, sets
//! `A3`/`A4`/`A5`/`A6` as exec does, puts the two return addresses on the
//! stack and enters `tc_Launch`. Both return addresses, and `ex_LaunchPoint`
//! (written to ExecBase +560), are runtime stubs:
//!
//! - [`LAUNCH_RETURN_STUB_ADDR`]: `tc_Launch` returned. Does what exec does
//!   next: `A5` = `tc_SPReg`, then the same as the launch point.
//! - [`LAUNCH_POINT_STUB_ADDR`]: `ex_LaunchPoint`, reached by a `jmp` or an
//!   `RTE`. Restores the context frame `A5` points at, so a `tc_Launch` that
//!   built a different frame (a signal frame for the handler, `PC` at the
//!   handler) resumes the task there, and one that did nothing resumes the
//!   task where it was.
//!
//! The frame is the only thing the restore reads, as in exec; the FPU
//! registers are the exception, kept on the side ([`LaunchInFlight`]) and put
//! back with the frame, since the null FPU frame this writes does not hold
//! them.
//!
//! # Supervisor mode
//!
//! Every volamos task runs in the CPU's reset (supervisor) state with one
//! stack (see `crate::dispatch`'s note on `Preempted`), so `tc_Launch`
//! already runs in supervisor mode, and `move a0,usp` works. The
//! `ixemul` signal path leaves by an `RTE` to a user-mode `SR`, which makes
//! the CPU's `A7` the `USP` it has just set; a later `RTE` back through
//! [`LAUNCH_POINT_STUB_ADDR`] puts the task's own `SR` and stack back.
//!
//! Real exec never switches a task out of supervisor mode, and a task here
//! is always in it, so a `Supervisor()` routine is told from the code
//! around it by its exception frame being on the stack
//! (`TaskScheduler::in_supervisor_routine`): no switch, and no relaunch,
//! happens until it is popped. Without that `ixemul` builds a signal frame
//! on top of the routine's, and the task resumes at garbage.
//!
//! # A task that keeps running
//!
//! On a real machine a running task is interrupted, and resumed through
//! `tc_Launch`, about ten times a second, because something else of the
//! system wakes (19 calls in 2 s measured on an A4000, one every 105 ms).
//! This runtime has no such tasks, so a task that has a `tc_Launch` has it
//! called at the first library call after `LAUNCH_TICK` (100 ms) with the
//! registers it made the call with, and resumes at the call: that is
//! when a signal that became pending while it ran is delivered. Only at a
//! call, so a task that spins without making one is not interrupted.
//! `ExecBase.DispCount` counts every dispatch, as `ixemul`'s
//! `force_task_switch()` waits for it to change, and `tc_TDNestCnt`/
//! `tc_IDNestCnt` are written for the call.
//!
//! What this does not do: `ixemul` forces a switch after a signal a task
//! sends itself (and `wait4()` after one it has pending) only from user
//! mode, which it learns by reading the `SR` through `Supervisor()`, and
//! the `SR` a task has here is a supervisor one. So such a signal waits for
//! the next relaunch instead of being delivered before the call returns.
//!
//! # `tc_TDNestCnt` and `tc_IDNestCnt`
//!
//! The nest counts are written into the task for the call, from the
//! scheduler's, as -1 (not inside `Forbid()`/`Disable()`) or the depth minus
//! one. The task's own bytes are otherwise never written (see
//! `crate::exectask`'s struct notes), so `ixemul` would always see 0, "in a
//! `Forbid()`", and never deliver.
//!
//! # Limits
//!
//! - Only the frames measured are written: 68020-and-later without FPU save
//!   state, and the 68040/68060's null FPU frame. A 68881/68882 on a 68020
//!   or 68030 gets the plain frame, which is unmeasured. A frame whose FPU
//!   state is not null is not restored: it is a run-stopping error.
//! - A relaunch is not made inside a `Supervisor()` routine, a trampolined
//!   hook or any other call of guest code from a handler: the call it would
//!   resume has no frame to retry from.
//! - The switch hook is "in flight" (no task switch is staged) from entry
//!   until the context is restored, or until the CPU leaves supervisor mode,
//!   which is how `ixemul`'s signal path leaves (it never returns here).
//!   `Runtime::run` ends it then ([`crate::dispatch`]'s `settle_launch`).
//!   A `tc_Launch` that never returns and never leaves supervisor mode
//!   keeps the switch hook in flight.

use crate::cpu::{AddressRegister, DataRegister};
use crate::cpu::{Cpu, FpuState, RegisterSnapshot};
use crate::dispatch::{
    DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LAUNCH_POINT_STUB_ADDR,
    LAUNCH_RETURN_STUB_ADDR,
};
use crate::exectask;
use crate::guestmem::GuestHeap;
use crate::memory::AddressSpace;
use crate::taskswitch::TaskScheduler;

/// Bytes of the supervisor stack `tc_Launch` hooks run on. `ixemul`'s
/// `sig_launch()` and the signal-delivery code it calls run on it.
const LAUNCH_STACK_BYTES: u32 = 16 * 1024;

/// Byte offset of `ExecBase.ex_LaunchPoint` from [`EXEC_LIBRARY_BASE`]:
/// 560 on a real Kickstart 3.1 (`offsetof` in the NDK header, and the value
/// `ixemul`'s `launch_glue` reads from `4:w`), which holds the address of
/// exec's context-restore routine.
pub(crate) const EXEC_BASE_LAUNCHPOINT_OFFSET: u32 = 560;

/// The supervisor `SR` bit.
const SR_SUPERVISOR: u16 = 0x2000;
/// The two trace bits.
const SR_TRACE: u16 = 0xC000;

/// Bytes of the context frame without an FPU save frame: `PC` (4), `SR`
/// (2), D0-D7 and A0-A6 (60).
const FRAME_BYTES: u32 = 4 + 2 + 15 * 4;
/// Bytes of the FPU save frame in front of it on a 68040/68060: the null
/// frame, which `FSAVE` writes for a task that has not used the FPU.
const FPU_NULL_FRAME_BYTES: u32 = 4;

/// Whether the context frame on this CPU starts with an FPU save frame.
fn has_fpu_frame<C: Cpu>(cpu: &C) -> bool {
    use crate::backend::CpuType;
    matches!(cpu.cpu_type(), CpuType::M68040 | CpuType::M68060)
}

/// Bytes of context frame for this CPU.
fn frame_len<C: Cpu>(cpu: &C) -> u32 {
    FRAME_BYTES
        + if has_fpu_frame(cpu) {
            FPU_NULL_FRAME_BYTES
        } else {
            0
        }
}

fn failed(handler: &str, message: String) -> DispatchError {
    DispatchError::HandlerFailed {
        library: "exec.library".to_string(),
        lvo: 0,
        handler_name: handler.to_string(),
        message,
    }
}

/// Starts `next`'s `tc_Launch` at `tc_launch` the way exec's dispatcher
/// does, in place of calling it as a plain subroutine: `snapshot` is the
/// state the task is resumed with, already restored into `cpu`. See the
/// module doc.
pub(crate) fn enter_tc_launch<C: Cpu>(
    cpu: &mut C,
    mem: &mut C::Memory,
    heap: &mut GuestHeap,
    tasks: &mut TaskScheduler,
    next: u32,
    snapshot: &RegisterSnapshot,
    tc_launch: u32,
) {
    let fpu_prefix = has_fpu_frame(cpu);
    let len = frame_len(cpu);
    let frame = snapshot.a[7].wrapping_sub(len);

    // The task's context, as exec's switch routine leaves it at `tc_SPReg`.
    let mut at = frame;
    if fpu_prefix {
        mem.write_u32(at, 0);
        at = at.wrapping_add(FPU_NULL_FRAME_BYTES);
    }
    mem.write_u32(at, snapshot.pc);
    mem.write_u16(at.wrapping_add(4), snapshot.sr);
    at = at.wrapping_add(6);
    for (i, &value) in snapshot.d.iter().enumerate() {
        mem.write_u32(at.wrapping_add(i as u32 * 4), value);
    }
    for (i, &value) in snapshot.a[..7].iter().enumerate() {
        mem.write_u32(at.wrapping_add(32 + i as u32 * 4), value);
    }
    mem.write_u32(next + exectask::TC_SPREG, frame);
    // exec's dispatcher has loaded the task's `Forbid()`/`Disable()` nesting
    // when it calls `tc_Launch`, and `ixemul` does not deliver a signal to a
    // task that is inside one (`sig_launch()`'s "smells kludgy" test of
    // `tc_TDNestCnt`/`tc_IDNestCnt`, which are -1 outside them). volamos
    // keeps the counts in the scheduler, not in the task.
    let (forbid, disable) = tasks.nest_counts();
    mem.write_u8(next + exectask::TC_TDNESTCNT, forbid as u8);
    mem.write_u8(next + exectask::TC_IDNESTCNT, disable as u8);

    // exec enters `tc_Launch` in supervisor mode with the registers its
    // dispatcher has at that point, and two return addresses on the stack.
    cpu.set_sr((snapshot.sr | SR_SUPERVISOR) & !SR_TRACE);
    cpu.set_address_register(AddressRegister(3), next);
    cpu.set_address_register(AddressRegister(4), LAUNCH_POINT_STUB_ADDR);
    cpu.set_address_register(AddressRegister(5), tc_launch);
    cpu.set_address_register(AddressRegister(6), EXEC_LIBRARY_BASE);
    // The supervisor stack is not the task's: the hook's own pushes (and
    // `ixemul`'s, which use `tc_SPReg` as the user stack and push signal
    // frames below it) must not land on the return addresses.
    let base = match tasks.launch_stack() {
        Some(base) => base,
        None => {
            let base = heap.alloc(mem, LAUNCH_STACK_BYTES).expect(
                "the guest heap has 16 KiB for the tc_Launch supervisor stack (--ram too small?)",
            );
            tasks.set_launch_stack(base);
            base
        }
    };
    let mut sp = base + LAUNCH_STACK_BYTES;
    for _ in 0..2 {
        sp -= 4;
        mem.write_u32(sp, LAUNCH_RETURN_STUB_ADDR);
    }
    cpu.set_address_register(AddressRegister(7), sp);
    if let Some(shadow) = mem.shadow_mut() {
        shadow.update_stack_pointer(sp);
    }
    cpu.set_pc(tc_launch);
    // The null FPU frame does not hold the registers: kept on the side, and
    // put back whenever the frame is restored, which is after a handler has
    // run on the `ixemul` signal path.
    if let Some(fpu) = snapshot.fpu {
        tasks.save_launch_fpu(next, frame, fpu);
    }
    tasks.begin_launch(next, frame);
}

/// The handler bound to [`LAUNCH_RETURN_STUB_ADDR`]: `tc_Launch` returned.
/// exec's dispatcher then takes `A5` from `tc_SPReg` and jumps to
/// `ex_LaunchPoint`.
pub(crate) fn launch_return_stub_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    if ctx.tasks.launch_in_flight().is_none() {
        return Err(failed(
            "tc_Launch",
            "a tc_Launch hook returned to exec's dispatcher when none was running its hook \
             (it returned twice, or after a context restore)"
                .to_string(),
        ));
    }
    let spreg = ctx.mem.read_u32(ctx.current_task + exectask::TC_SPREG);
    ctx.cpu.set_address_register(AddressRegister(5), spreg);
    restore_context(ctx, "tc_Launch")
}

/// The handler bound to [`LAUNCH_POINT_STUB_ADDR`], which is
/// `ex_LaunchPoint`: restores the context frame `A5` points at.
pub(crate) fn launch_point_stub_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    restore_context(ctx, "ex_LaunchPoint")
}

/// `ex_LaunchPoint`: resumes at the context frame in `A5`: `SR`, `PC` and the
/// registers from it, and the stack at the address after it.
fn restore_context<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    handler: &str,
) -> Result<(), DispatchError> {
    let frame = ctx.cpu.address_register(AddressRegister(5));
    let mut at = frame;
    if has_fpu_frame(ctx.cpu) {
        let fsave = ctx.mem.read_u32(at);
        if fsave != 0 {
            return Err(failed(
                handler,
                format!(
                    "the context frame at {frame:#010x} has an FPU save frame ({fsave:#010x}); \
                     only the null frame is supported"
                ),
            ));
        }
        at = at.wrapping_add(FPU_NULL_FRAME_BYTES);
    }
    let pc = ctx.mem.read_u32(at);
    let sr = ctx.mem.read_u16(at.wrapping_add(4));
    at = at.wrapping_add(6);
    // The FPU registers go back with the frame they belong to.
    ctx.tasks.end_launch();
    let fpu: Option<FpuState> = ctx.tasks.take_launch_fpu(ctx.current_task, frame);

    // The status register first: with the supervisor bit it changes, the CPU
    // swaps to the other stack pointer, which the stack is then set on.
    ctx.cpu.set_sr(sr);
    for i in 0..8u8 {
        let value = ctx.mem.read_u32(at.wrapping_add(u32::from(i) * 4));
        ctx.cpu.set_data_register(DataRegister(i), value);
    }
    for i in 0..7u8 {
        let value = ctx.mem.read_u32(at.wrapping_add(32 + u32::from(i) * 4));
        ctx.cpu.set_address_register(AddressRegister(i), value);
    }
    let sp = at.wrapping_add(60);
    ctx.cpu.set_address_register(AddressRegister(7), sp);
    ctx.cpu.set_pc(pc);
    if let Some(fpu) = &fpu {
        ctx.cpu.set_fpu_state(fpu);
    }
    if let Some(shadow) = ctx.mem.shadow_mut() {
        shadow.update_stack_pointer(sp);
    }
    // The frame was the task's own `tc_SPReg`; a running task's is stale.
    ctx.continuations.skip_epilogue_once();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::memory::FlatMemory;
    use std::time::Duration;

    // A tiny hand assembler, enough for the guests here. The guests run on
    // the 68000 `M68kCpu::new()` is, whose context frame is the plain one.
    const RTS: u16 = 0x4E75;
    const RTE: u16 = 0x4E73;

    /// Where the data (the `done` flag and the hook's records) sit, and
    /// where the hook and the redirect target are loaded: well apart from the
    /// main code, which is short.
    const DONE: u32 = 0x1_0000;
    const OUT: u32 = 0x1_0010;
    const HOOK_AT: u32 = 0x8000;
    const REDIRECT_AT: u32 = 0x8200;

    fn long(v: u32) -> [u16; 2] {
        [(v >> 16) as u16, v as u16]
    }
    /// `MOVE.L #imm,Dn`.
    fn move_l_imm_d(n: u16, v: u32) -> Vec<u16> {
        [&[0x203C | (n << 9)][..], &long(v)].concat()
    }
    /// `MOVEA.L #imm,An`.
    fn movea_l_imm(n: u16, v: u32) -> Vec<u16> {
        [&[0x207C | (n << 9)][..], &long(v)].concat()
    }
    /// `MOVE.L Dn,abs.l`.
    fn move_l_d_abs(n: u16, addr: u32) -> Vec<u16> {
        [&[0x23C0 | n][..], &long(addr)].concat()
    }
    /// `MOVE.L An,abs.l`.
    fn move_l_a_abs(n: u16, addr: u32) -> Vec<u16> {
        [&[0x23C8 | n][..], &long(addr)].concat()
    }
    /// `MOVE.L abs.l,Dn`.
    fn move_l_abs_d(n: u16, addr: u32) -> Vec<u16> {
        [&[0x2039 | (n << 9)][..], &long(addr)].concat()
    }
    /// `TST.L abs.l`.
    fn tst_l_abs(addr: u32) -> Vec<u16> {
        [&[0x4AB9][..], &long(addr)].concat()
    }

    fn load(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        for (i, w) in words.iter().enumerate() {
            mem.write_u16(addr + i as u32 * 2, *w);
        }
    }

    /// `done = 1`.
    fn set_done() -> Vec<u16> {
        [move_l_imm_d(0, 1), move_l_d_abs(0, DONE)].concat()
    }

    /// A guest: `before`, then a spin until `DONE` is non-zero, then `after`
    /// and `rts` (exit code D0). `hook` is the task's `tc_Launch`, `redirect`
    /// is loaded at [`REDIRECT_AT`]. The launch tick is 1 ms, so the spin is
    /// interrupted at once.
    fn guest(
        before: Vec<u16>,
        after: Vec<u16>,
        hook: Vec<u16>,
        redirect: Vec<u16>,
    ) -> Runtime<M68kCpu> {
        guest_on(M68kCpu::new(), before, after, hook, redirect)
    }

    fn guest_on(
        cpu: M68kCpu,
        before: Vec<u16>,
        after: Vec<u16>,
        hook: Vec<u16>,
        redirect: Vec<u16>,
    ) -> Runtime<M68kCpu> {
        let entry = TRAP_TABLE_END;
        let mut main = before;
        // The spin makes a library call each time round, FindTask(NULL):
        // a task is launched at a call.
        let spin_start = main.len();
        main.extend_from_slice(&movea_l_imm(6, EXEC_LIBRARY_BASE));
        main.push(0x93C9); // suba.l a1,a1
        main.extend_from_slice(&[0x4EAE, 0xFEDA]); // jsr -294(a6)
        main.extend_from_slice(&tst_l_abs(DONE));
        let back = -(((main.len() - spin_start) * 2 + 2) as i32);
        main.push(0x6700 | (back as u16 & 0xFF)); // beq.s spin
        main.extend_from_slice(&after);
        main.push(RTS);
        assert!(
            entry + main.len() as u32 * 2 < HOOK_AT,
            "main code is short"
        );
        let mut mem = FlatMemory::new(0x10_0000);
        load(&mut mem, entry, &main);
        load(&mut mem, HOOK_AT, &hook);
        load(&mut mem, REDIRECT_AT, &redirect);
        mem.write_u32(DONE, 0);
        let mut rt = Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry,
                load_end: OUT + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let task = rt.current_task();
        rt.memory_mut()
            .write_u8(task + exectask::TC_FLAGS, exectask::TF_LAUNCH);
        rt.memory_mut()
            .write_u32(task + exectask::TC_LAUNCH_OFFSET, HOOK_AT);
        rt.set_launch_tick(Duration::from_millis(1));
        rt
    }

    #[test]
    fn tc_launch_is_entered_the_way_exec_enters_it() {
        // The hook records what it finds, marks the spin done and returns to
        // exec (the first return address). `before` records the stack
        // pointer the task runs on.
        let before = [vec![0x200F], move_l_d_abs(0, OUT + 40)].concat(); // move.l sp,d0
        let mut hook = Vec::new();
        hook.extend_from_slice(&move_l_a_abs(3, OUT)); // A3
        hook.extend_from_slice(&move_l_a_abs(4, OUT + 4)); // A4
        hook.extend_from_slice(&move_l_a_abs(5, OUT + 8)); // A5
        hook.extend_from_slice(&move_l_a_abs(6, OUT + 12)); // A6
        hook.extend_from_slice(&[0x200F]); // move.l sp,d0
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 16));
        hook.extend_from_slice(&[0x2017]); // move.l (sp),d0
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 20));
        hook.extend_from_slice(&[0x202F, 0x0004]); // move.l 4(sp),d0
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 24));
        hook.extend_from_slice(&[0x40C0]); // move.w sr,d0
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 28));
        hook.extend_from_slice(&move_l_abs_d(0, EXEC_LIBRARY_BASE + 284)); // DispCount
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 32));
        hook.extend_from_slice(&[0x206B, 0x0036]); // movea.l 54(a3),a0: tc_SPReg
        hook.extend_from_slice(&move_l_a_abs(0, OUT + 36));
        hook.extend_from_slice(&[0x2010]); // move.l (a0),d0: the frame's PC
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 44));
        hook.extend_from_slice(&set_done());
        hook.push(RTS);

        let mut rt = guest(before, Vec::new(), hook, Vec::new());
        let task = rt.current_task();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let mem = rt.memory();
        assert_eq!(mem.read_u32(OUT), task, "A3 is the incoming task");
        assert_eq!(
            mem.read_u32(OUT + 4),
            LAUNCH_POINT_STUB_ADDR,
            "A4 is ex_LaunchPoint"
        );
        assert_eq!(
            mem.read_u32(EXEC_LIBRARY_BASE + EXEC_BASE_LAUNCHPOINT_OFFSET),
            LAUNCH_POINT_STUB_ADDR,
            "ex_LaunchPoint is at ExecBase +560"
        );
        assert_eq!(mem.read_u32(OUT + 8), HOOK_AT, "A5 is tc_Launch");
        assert_eq!(mem.read_u32(OUT + 12), EXEC_LIBRARY_BASE, "A6 is ExecBase");
        assert_eq!(
            mem.read_u32(OUT + 20),
            LAUNCH_RETURN_STUB_ADDR,
            "first return address"
        );
        assert_eq!(
            mem.read_u32(OUT + 24),
            LAUNCH_RETURN_STUB_ADDR,
            "second return address"
        );
        assert_eq!(mem.read_u32(OUT + 28) & 0x2000, 0x2000, "supervisor mode");
        assert_eq!(
            mem.read_u32(OUT + 32),
            1,
            "the relaunch is the first dispatch"
        );
        // The frame is on the task's stack, ending at the task's stack
        // pointer, and the hook's own stack is somewhere else.
        let task_sp = mem.read_u32(OUT + 40);
        let spreg = mem.read_u32(OUT + 36);
        // The task was interrupted at its library call, so a return address
        // (the call's `jsr`) is on its stack.
        assert_eq!(
            spreg + 66,
            task_sp - 4,
            "tc_SPReg is a 66 byte frame below the task's sp"
        );
        let ssp = mem.read_u32(OUT + 16);
        assert!(
            ssp.abs_diff(task_sp) > 0x1000,
            "the hook runs on a supervisor stack of its own: {ssp:#x} vs {task_sp:#x}"
        );
        let pc = mem.read_u32(OUT + 44);
        // The call is retried: the task resumes at its vector.
        assert_eq!(
            pc,
            EXEC_LIBRARY_BASE - 294,
            "the frame's PC is the FindTask vector the spin called"
        );
        assert_eq!(
            mem.read_u8(task + exectask::TC_TDNESTCNT),
            0xFF,
            "not in Forbid()"
        );
        assert_eq!(
            mem.read_u8(task + exectask::TC_IDNESTCNT),
            0xFF,
            "not in Disable()"
        );
    }

    #[test]
    fn a_tc_launch_that_returns_resumes_the_task_with_its_registers_intact() {
        // D2-D7 and A2 hold sentinels the whole time; the hook clobbers every
        // register; the task, resumed, still has its own.
        let sentinels = [
            0x1111_1111u32,
            0x2222_2222,
            0x3333_3333,
            0x4444_4444,
            0x5555_5555,
            0x6666_6666,
        ];
        let mut before = Vec::new();
        for (n, v) in (2u16..=7).zip(sentinels) {
            before.extend_from_slice(&move_l_imm_d(n, v));
        }
        before.extend_from_slice(&movea_l_imm(2, 0x0A0A_0A0A));
        let mut hook = Vec::new();
        for n in 0..8u16 {
            hook.extend_from_slice(&move_l_imm_d(n, 0xDEAD_0000 + u32::from(n)));
        }
        for n in 0..3u16 {
            hook.extend_from_slice(&movea_l_imm(n, 0xBAD0_0000 + u32::from(n)));
        }
        hook.extend_from_slice(&set_done());
        hook.push(RTS);
        // After the spin: D0 = (D2 + .. + D7 + A2) - what they should sum to.
        let expected = sentinels
            .iter()
            .fold(0x0A0A_0A0Au32, |a, b| a.wrapping_add(*b));
        let mut after = vec![0x2002]; // move.l d2,d0
        for n in 3..=7u16 {
            after.push(0xD080 | n); // add.l dn,d0
        }
        after.push(0xD08A); // add.l a2,d0
        after.extend_from_slice(&move_l_imm_d(1, expected));
        after.push(0x9081); // sub.l d1,d0
        let mut rt = guest(before, after, hook, Vec::new());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "the registers came back");
    }

    #[test]
    fn leaving_through_ex_launch_point_resumes_the_task_from_the_frame_a5_points_at() {
        // `ixemul` does this to deliver a signal: the hook builds the frame
        // the task resumes from (here, the same one with another PC), backs
        // the supervisor stack up by the two return addresses, and jumps to
        // ex_LaunchPoint (A4) with A5 = the frame.
        let mut hook = Vec::new();
        hook.extend_from_slice(&[0x2A6B, 0x0036]); // movea.l 54(a3),a5
        hook.extend_from_slice(&[0x2ABC]); // move.l #redirect,(a5)
        hook.extend_from_slice(&long(REDIRECT_AT));
        hook.extend_from_slice(&[0x508F]); // addq.l #8,sp
        hook.extend_from_slice(&[0x4ED4]); // jmp (a4)
        // The task was interrupted at its library call, with the call's
        // return address on the stack: dropped, to return to exec's exit.
        let mut redirect = vec![0x588F]; // addq.l #4,sp
        redirect.extend_from_slice(&set_done());
        redirect.extend_from_slice(&move_l_imm_d(0, 0x77));
        redirect.push(RTS);
        let mut rt = guest(Vec::new(), move_l_imm_d(0, 0x11), hook, redirect);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0x77,
            "the task resumed at the PC the hook wrote into the frame"
        );
        assert!(!rt.launch_in_flight(), "the launch is over");
    }

    #[test]
    fn a_tc_launch_that_leaves_supervisor_mode_does_not_keep_the_task_from_being_switched() {
        // `ixemul`'s signal delivery leaves tc_Launch by an RTE to the handler
        // in user mode, never to the return stubs: the launch is over then,
        // and the switch hook is not in flight. On every CPU model, with the
        // frame the model's RTE pops: a format word on the 68010 and later.
        use crate::backend::CpuType;
        for cpu_type in [
            CpuType::M68000,
            CpuType::M68020,
            CpuType::M68030,
            CpuType::M68040,
            CpuType::M68060,
        ] {
            let mut hook = Vec::new();
            hook.extend_from_slice(&[0x206B, 0x0036]); // movea.l 54(a3),a0: the frame
            let frame = if cpu_type == CpuType::M68040 || cpu_type == CpuType::M68060 {
                70
            } else {
                66
            };
            hook.extend_from_slice(&[0x41E8, frame]); // lea frame(a0),a0: the task's sp
            hook.extend_from_slice(&[0x4E60]); // move a0,usp
            if cpu_type != CpuType::M68000 {
                hook.extend_from_slice(&[0x3F3C, 0x0020]); // move.w #$20,-(sp): format 0
            }
            hook.extend_from_slice(&[0x2F3C]); // move.l #resume,-(sp)
            hook.extend_from_slice(&long(REDIRECT_AT));
            hook.extend_from_slice(&[0x3F3C, 0x0000]); // move.w #0,-(sp): a user SR
            hook.push(RTE);
            let mut resume = vec![0x588F]; // addq.l #4,sp: the call's return address
            resume.extend_from_slice(&set_done());
            resume.extend_from_slice(&move_l_imm_d(0, 0x55));
            resume.push(RTS); // to the exit stub, in user mode
            let cpu = M68kCpu::with_config(cpu_type, true);
            let mut rt = guest_on(cpu, Vec::new(), move_l_imm_d(0, 0x11), hook, resume);
            let mut out = Vec::new();
            let code = rt.run(&mut out, None).expect("run should succeed");
            assert_eq!(code, 0x55, "the task ran on in user mode ({cpu_type:?})");
            assert!(
                !rt.launch_in_flight(),
                "the launch ended when the task left supervisor mode ({cpu_type:?})"
            );
        }
    }

    #[test]
    fn on_a_68040_the_context_frame_starts_with_a_null_fpu_save_frame() {
        // As measured on Kickstart 3.1 on a 68040: the frame at tc_SPReg is
        // [FSAVE null frame, 4 bytes][PC.l][SR.w][D0-D7, A0-A6], 70 bytes.
        let before = [vec![0x200F], move_l_d_abs(0, OUT + 40)].concat(); // move.l sp,d0
        let mut hook = Vec::new();
        hook.extend_from_slice(&[0x206B, 0x0036]); // movea.l 54(a3),a0: tc_SPReg
        hook.extend_from_slice(&move_l_a_abs(0, OUT + 36));
        hook.extend_from_slice(&[0x2010]); // move.l (a0),d0: the FSAVE frame
        hook.extend_from_slice(&move_l_d_abs(0, OUT));
        hook.extend_from_slice(&[0x2028, 0x0004]); // move.l 4(a0),d0: the PC
        hook.extend_from_slice(&move_l_d_abs(0, OUT + 44));
        hook.extend_from_slice(&set_done());
        hook.push(RTS);
        let cpu = M68kCpu::with_config(crate::backend::CpuType::M68040, true);
        let mut rt = guest_on(cpu, before, Vec::new(), hook, Vec::new());
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let mem = rt.memory();
        assert_eq!(mem.read_u32(OUT), 0, "the null FPU frame");
        assert_eq!(
            mem.read_u32(OUT + 36) + 70,
            mem.read_u32(OUT + 40) - 4,
            "the frame is 70 bytes below the task's sp"
        );
        let pc = mem.read_u32(OUT + 44);
        assert_eq!(pc, EXEC_LIBRARY_BASE - 294, "the PC follows it");
    }
}
