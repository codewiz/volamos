//! `exec.library`'s interrupt calls: loud stubs for the hardware-interrupt
//! registration calls (`SetIntVector`, `AddIntServer`, `RemIntServer`) and
//! a real, hardware-free `Cause()` (software interrupts).
//!
//! # Why the stubs fail instead of registering
//!
//! This runtime has no interrupt sources: no custom-chip model, no timer
//! tick, no VBlank. A server added with `AddIntServer(INTB_PORTS, ...)`
//! would never run, and a program that depends on it (a game loop paced
//! by a VBlank server, a library whose init hooks `INTB_PORTS`) would
//! hang or misbehave far from the real cause. None of the three calls has
//! an API-level failure return (`SetIntVector` returns the old vector, the
//! others return nothing), so the only honest answer is to stop the run
//! with a [`DispatchError::HandlerFailed`] that says what was asked for.
//!
//! # The one exception: `INTB_VERTB`
//!
//! `AddIntServer`/`RemIntServer` accept `INTB_VERTB` instead of refusing
//! it (issue #136's "possible later upgrade", decided for this real
//! program: issue #178's `ixemul.library` 80.1, whose `OpenLibrary`
//! unconditionally adds a VERTB server -- `ix_timer`, driving
//! `setitimer()`/`alarm()` -- so refusing it would make every ixemul
//! program fail at library-open time, long before anything it actually
//! does cares about interval timers). The server is linked onto
//! [`VertbServers`] (and unlinked by `RemIntServer`) but never run: this
//! runtime still has no VBlank tick to drive it, so a program whose
//! *correctness*, not just its timers, depends on this server firing
//! will still misbehave -- just not at `OpenLibrary` time. Every other
//! `INTB_*` still gets the loud stub above.
//!
//! # `Cause()`
//!
//! Software interrupts are deterministic and need no hardware, so they
//! are implemented for real, following the autodoc's IMPLEMENTATION
//! notes: a node whose `ln_Type` is already `NT_SOFTINT` is pending and is
//! ignored (no nest count); otherwise it is marked `NT_SOFTINT` and queued
//! on one of exec's five priority levels (`ln_Pri` of -32, -16, 0, +16,
//! +32; in-between values are truncated downwards, as the real
//! `asr #4` indexing does). A priority outside -32..=+32 is rejected
//! with a [`DispatchError::HandlerFailed`] (the autodoc says such values
//! "are not allowed"; real exec would index past its five-entry
//! `SoftIntList` array and corrupt `ExecBase`), as is a `NULL` node or a
//! node with `is_Code == NULL`. Validation happens before anything is
//! written, so a rejected `Cause` leaves the node untouched. The
//! node's type returns to `NT_INTERRUPT` when it is taken off the queue,
//! *before* its handler runs, so a handler may `Cause()` its own node
//! again.
//!
//! ## When the handler runs
//!
//! Real `Cause()` from task level with interrupts enabled preempts the
//! caller, i.e. the handler has run by the time `Cause` returns. This
//! runtime does exactly that, `Forbid()` or not. Inside `Disable()` the
//! node is queued and runs as the outermost `Enable()` returns, which is
//! what real Kickstart 3.1 does (checked under Copperline, issue #463).
//! A handler that itself calls `Cause()` queues the new node; it runs
//! after the current handler returns, still inside the outermost `Cause`,
//! highest priority first and FIFO within a level.
//!
//! ## `PA_SOFTINT` message ports
//!
//! A message put or replied to a port whose `mp_Flags` action is
//! `PA_SOFTINT` `Cause()`s the `struct Interrupt` in its `mp_SoftInt`
//! (NDK 3.2 `exec.doc` `PutMsg`; issue #463). The node is queued by
//! [`crate::execlist::signal_port_task`], which every delivery path
//! goes through -- `PutMsg`, `ReplyMsg`, a timer request or filesystem
//! packet replied host-side -- and [`crate::dispatch::Runtime::run`]
//! starts the queue as soon as the library call that delivered the
//! message returns: before the caller goes on, as on Kickstart 3.1,
//! where `PutMsg` and `ReplyMsg` have run the handler by the time they
//! return, under `Forbid()` too. `Wait`, `WaitPort`, `Delay` and the
//! synchronous timer waits check the timers before they block, and a
//! timer request replied to such a port is often the very thing that
//! would wake them (its handler `Signal`s the task): so rather than block
//! (or report a deadlock) they run the queue first and are then re-run
//! from scratch, the same re-trap a woken blocked call gets
//! ([`retry_after_softints`]). Any other call that switches tasks (a
//! semaphore or pipe wait, `Permit`, `SetTaskPri`), or already runs guest
//! code of its own, leaves the queue to the next library call. A bad node
//! (`is_Code` `NULL`, `ln_Pri` out of range) stops the run with an error
//! naming the port, since delivering a message has no way to fail.
//!
//! `Disable()` nesting is kept per task, as real exec's `tc_IDNestCnt`
//! is: [`crate::taskswitch::TaskScheduler`] saves and restores it at
//! every switch, so a task blocked inside `Disable()` doesn't hold back
//! another's interrupts.
//!
//! ## Registers
//!
//! The handler is entered with `A1` = `is_Data`, `A5` = `is_Code`,
//! `A6` = ExecBase. `D0`/`D1`/`A0`/`A1`/`A5` are scratch for the handler
//! and all other registers must be preserved. Unlike other interrupt
//! types, the `Cause` autodoc's BUGS section says a software interrupt
//! handler **must preserve `A6`**, and real hardware relies on that;
//! volamos merely tolerates a handler that trashes `A6` (or `A5`), since
//! it sets `A6` fresh for every handler and restores the interrupted
//! code's `D0`/`D1`/`A0`/`A1`/`A5`/`A6` once the queue has drained (a
//! real interrupt return is transparent to the interrupted code). That
//! matters on the way out of a library call that delivered a message:
//! `Wait`'s result in `D0` must survive the interrupt it ran. So a guest
//! that works here by trashing `A6` in a soft-interrupt handler is still
//! wrong on a real machine.
//!
//! Handlers here run in user mode on the caller's task stack, whereas
//! real software interrupts run in supervisor mode on the system stack,
//! so calls a real interrupt forbids (anything that can `Wait`) are not
//! caught.
//!
//! Each queued handler is run through
//! [`crate::dispatch::ContinuationStack::trampoline`]; the continuation
//! that follows one handler's return starts the next, so a whole queue
//! drains through one chain of continuations.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable};
use crate::lvos::exec::EXEC_LVOS;
use crate::memory::AddressSpace;

/// `ln_Type` offset within `struct Node`.
const LN_TYPE: u32 = 8;
/// `ln_Pri` offset within `struct Node`.
const LN_PRI: u32 = 9;
/// `is_Data` offset within `struct Interrupt` (after the 14-byte Node).
const IS_DATA: u32 = 14;
/// `is_Code` offset within `struct Interrupt`.
const IS_CODE: u32 = 18;
/// `NT_INTERRUPT` (`<exec/nodes.h>`).
const NT_INTERRUPT: u8 = 2;
/// `NT_SOFTINT` (`<exec/nodes.h>`): "internal flag used by SoftInts".
const NT_SOFTINT: u8 = 11;
/// `INTB_VERTB` (`<hardware/intbits.h>`): the one interrupt number
/// `AddIntServer`/`RemIntServer` accept instead of refusing -- see this
/// module's doc.
const INTB_VERTB: u32 = 5;

/// Interrupt-server nodes registered on [`INTB_VERTB`] via
/// `AddIntServer`, in registration order -- see this module's doc for
/// why they're tracked but never run. A `Vec` rather than a real linked
/// list through the nodes' own `ln_Succ`/`ln_Pred` (as real exec would
/// use) since nothing reads this list as guest memory; only
/// `RemIntServer`'s own removal needs it.
#[derive(Default)]
struct VertbServers(Vec<u32>);

/// Number of software-interrupt priority levels (-32, -16, 0, +16, +32).
const LEVELS: usize = 5;

/// Maps an `ln_Pri` byte to its queue index, 0 (lowest, -32) to 4
/// (highest, +32): `(pri >> 4) + 2` on the signed value. `None` for a
/// priority outside -32..=+32, which the autodoc disallows.
fn level_for_priority(pri: i8) -> Option<usize> {
    (-32..=32)
        .contains(&pri)
        .then(|| ((i32::from(pri) >> 4) + 2) as usize)
}

fn cause_error(message: String) -> DispatchError {
    DispatchError::HandlerFailed {
        library: "exec.library".to_string(),
        lvo: -180,
        handler_name: "Cause".to_string(),
        message,
    }
}

/// Names `INTB_*` bit numbers from `<hardware/intbits.h>` (0-14) plus
/// `INTB_NMI` (15, `<exec/interrupts.h>`) for the stub messages.
fn intb_name(num: u32) -> String {
    const NAMES: [&str; 16] = [
        "INTB_TBE",
        "INTB_DSKBLK",
        "INTB_SOFTINT",
        "INTB_PORTS",
        "INTB_COPER",
        "INTB_VERTB",
        "INTB_BLIT",
        "INTB_AUD0",
        "INTB_AUD1",
        "INTB_AUD2",
        "INTB_AUD3",
        "INTB_RBF",
        "INTB_DSKSYNC",
        "INTB_EXTER",
        "INTB_INTEN",
        "INTB_NMI",
    ];
    // The autodoc encodes intNum in D0 bits 0-4.
    let n = num & 0x1F;
    match NAMES.get(n as usize) {
        Some(name) => format!("{name} ({n})"),
        None => format!("unknown interrupt number {n}"),
    }
}

/// Pending software interrupts: queued by `Cause` and by a message
/// arriving at a `PA_SOFTINT` port (issue #463), run by
/// [`run_pending_softints`]. Kept in the
/// [`crate::taskswitch::TaskScheduler`] because every path that delivers
/// a message -- `PutMsg`, `ReplyMsg`, a timer request completing, a
/// filesystem packet's reply -- already has it at hand.
#[derive(Debug, Default)]
pub(crate) struct SoftInts {
    /// One FIFO of node addresses per priority level, lowest level first.
    queues: [VecDeque<u32>; LEVELS],
    /// The registers a handler may change -- `D0`/`D1`/`A0`/`A1`/`A5`/
    /// `A6`, in [`SAVED_REGS`] order -- as the interrupted code had them,
    /// saved while a drain is in progress and put back after it, so an
    /// interrupt run on the way out of a library call can't disturb its
    /// result. `Some` is also the "a drain is already running" flag.
    saved: Option<[u32; 6]>,
    /// Why a node queued from a message port couldn't be (a `NULL`
    /// `is_Code`, an out-of-range `ln_Pri`): delivering a message has no
    /// way to fail, so it is reported by the next [`run_pending_softints`].
    error: Option<String>,
    /// The running task's `Disable()` nesting: while non-zero, queued
    /// interrupts wait (see the module docs). Per task, like real exec's
    /// `tc_IDNestCnt`: [`crate::taskswitch::TaskScheduler`] saves it at
    /// each switch and restores the incoming task's.
    pub(crate) disabled: u32,
}

/// The registers [`SoftInts::saved`] holds, and the order it holds
/// them in: `(is_address_register, number)`.
const SAVED_REGS: [(bool, u8); 6] = [
    (false, 0),
    (false, 1),
    (true, 0),
    (true, 1),
    (true, 5),
    (true, 6),
];

impl SoftInts {
    /// `Disable()`: hold software interrupts back.
    pub(crate) fn disable(&mut self) {
        self.disabled = self.disabled.saturating_add(1);
    }

    /// `Enable()`: the outermost one lets pending interrupts run, as the
    /// call returns.
    pub(crate) fn enable(&mut self) {
        self.disabled = self.disabled.saturating_sub(1);
    }

    /// Queues `node` as `Cause(node)` does (see the module docs): ignored
    /// if already pending, else validated, marked `NT_SOFTINT` and put on
    /// its priority level. `Err` says why it can't run; the node is left
    /// untouched then.
    pub(crate) fn queue<M: AddressSpace + ?Sized>(
        &mut self,
        mem: &mut M,
        node: u32,
    ) -> Result<(), String> {
        if mem.read_u8(node.wrapping_add(LN_TYPE)) == NT_SOFTINT {
            return Ok(()); // already pending; no nest count
        }
        // Validate everything before touching the node.
        if mem.read_u32(node + IS_CODE) == 0 {
            return Err(format!(
                "software interrupt node {node:#010x} has is_Code == NULL"
            ));
        }
        let pri = mem.read_u8(node + LN_PRI) as i8;
        let Some(level) = level_for_priority(pri) else {
            return Err(format!(
                "software interrupt node {node:#010x}: ln_Pri {pri} is outside the -32..=+32 \
                 range software interrupts allow (real exec would index past its five \
                 SoftIntList queues)"
            ));
        };
        mem.write_u8(node.wrapping_add(LN_TYPE), NT_SOFTINT);
        self.queues[level].push_back(node);
        Ok(())
    }

    /// Whether `node` could be queued by [`Self::queue`]: the checks a
    /// device makes when it is *given* an interrupt to run later
    /// (`TD_ADDCHANGEINT`), so a bad node is refused then rather than
    /// when the disk changes.
    pub(crate) fn validate_node<M: AddressSpace + ?Sized>(
        mem: &M,
        node: u32,
    ) -> Result<(), String> {
        if mem.read_u32(node + IS_CODE) == 0 {
            return Err(format!(
                "software interrupt node {node:#010x} has is_Code == NULL"
            ));
        }
        let pri = mem.read_u8(node + LN_PRI) as i8;
        if level_for_priority(pri).is_none() {
            return Err(format!(
                "software interrupt node {node:#010x}: ln_Pri {pri} is outside the -32..=+32 range"
            ));
        }
        Ok(())
    }

    /// [`Self::queue`] for an interrupt a device holds for `source` (what
    /// the error message names): there is no caller to fail, so a bad
    /// node is kept for [`run_pending_softints`] to report.
    pub(crate) fn queue_for_device<M: AddressSpace + ?Sized>(
        &mut self,
        mem: &mut M,
        source: &str,
        node: u32,
    ) {
        if let Err(e) = self.queue(mem, node) {
            self.error.get_or_insert(format!("{source}: {e}"));
        }
    }

    /// [`Self::queue`] for a message port's `mp_SoftInt`, which has no
    /// caller to fail to: a bad node is kept for [`run_pending_softints`]
    /// to report.
    pub(crate) fn queue_from_port<M: AddressSpace + ?Sized>(
        &mut self,
        mem: &mut M,
        port: u32,
        node: u32,
    ) {
        if let Err(e) = self.queue(mem, node) {
            self.error
                .get_or_insert(format!("PA_SOFTINT port {port:#010x}: {e}"));
        }
    }
}

/// Runs every pending software interrupt before the guest goes on: what
/// real exec does as a `Cause()`d interrupt fires, with interrupts
/// enabled, before the call that caused it returns. Called by `Cause`
/// itself and by [`crate::dispatch::Runtime::run`] after any library
/// call that queued one without running it (a `PutMsg` to a
/// `PA_SOFTINT` port, a timer request replied there). A no-op while a
/// drain is already running, which picks up the new node itself.
/// Makes at most one trampoline call.
pub(crate) fn run_pending_softints<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let softints = &mut ctx.tasks.softints;
    if let Some(e) = &softints.error {
        // Fatal, so left set: nothing runs after it anyway.
        return Err(cause_error(e.clone()));
    }
    if softints.saved.is_some()
        || softints.disabled > 0
        || softints.queues.iter().all(VecDeque::is_empty)
    {
        return Ok(());
    }
    softints.saved = Some(SAVED_REGS.map(|(address, n)| {
        if address {
            ctx.cpu.address_register(AddressRegister(n))
        } else {
            ctx.cpu.data_register(DataRegister(n))
        }
    }));
    drain_step(ctx)
}

/// For a call that is about to block (or to give up as a deadlock)
/// while a software interrupt is still waiting to run -- typically one
/// its own timer check just queued, whose handler may well be what
/// `Signal`s the task (issue #463). Runs the interrupts first, then
/// re-executes the call from scratch at `ctx.trap_pc`, the same re-trap
/// a woken blocked call gets, by leaving `trap_pc` as the address the
/// drain returns to. `Ok(false)` when nothing is waiting, and the call
/// goes on to block; on `Ok(true)` it must return at once, without
/// touching any register.
pub(crate) fn retry_after_softints<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<bool, DispatchError> {
    if !softints_pending(&ctx.tasks.softints) {
        return Ok(false);
    }
    let sp = ctx.cpu.address_register(AddressRegister(7)).wrapping_sub(4);
    ctx.mem.write_u32(sp, ctx.trap_pc);
    ctx.cpu.set_address_register(AddressRegister(7), sp);
    ctx.tasks.note_retry(ctx.trap_pc);
    run_pending_softints(ctx)?;
    Ok(true)
}

/// Whether a software interrupt is waiting for [`run_pending_softints`].
pub(crate) fn softints_pending(softints: &SoftInts) -> bool {
    softints.error.is_some()
        || (softints.saved.is_none()
            && softints.disabled == 0
            && softints.queues.iter().any(|q| !q.is_empty()))
}

/// Starts the next pending handler, or finishes the drain by restoring
/// the interrupted code's registers. Runs inside a library-call dispatch or a
/// continuation dispatch; either way it makes at most one trampoline call.
fn drain_step<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let next = ctx
        .tasks
        .softints
        .queues
        .iter_mut()
        .rev()
        .find_map(VecDeque::pop_front);
    let Some(node) = next else {
        if let Some(saved) = ctx.tasks.softints.saved.take() {
            for ((address, n), value) in SAVED_REGS.into_iter().zip(saved) {
                if address {
                    ctx.cpu.set_address_register(AddressRegister(n), value);
                } else {
                    ctx.cpu.set_data_register(DataRegister(n), value);
                }
            }
        }
        return Ok(());
    };

    // Back to NT_INTERRUPT before the handler runs, as real exec does.
    ctx.mem.write_u8(node.wrapping_add(LN_TYPE), NT_INTERRUPT);
    let data = ctx.mem.read_u32(node + IS_DATA);
    let code = ctx.mem.read_u32(node + IS_CODE); // non-NULL: checked at Cause time
    ctx.cpu.set_address_register(AddressRegister(1), data);
    ctx.cpu.set_address_register(AddressRegister(5), code);
    ctx.cpu
        .set_address_register(AddressRegister(6), EXEC_LIBRARY_BASE);
    ctx.continuations
        .trampoline(ctx.cpu, ctx.mem, code, drain_step);
    Ok(())
}

fn stub_error<C: Cpu>(
    ctx: &HandlerContext<'_, C>,
    lvo: i32,
    name: &str,
    what: &str,
) -> DispatchError {
    let int = intb_name(ctx.cpu.data_register(DataRegister(0)));
    let node = ctx.cpu.address_register(AddressRegister(1));
    DispatchError::HandlerFailed {
        library: "exec.library".to_string(),
        lvo,
        handler_name: name.to_string(),
        message: format!(
            "{name}({int}, {node:#010x}) requested {what}, but this runtime never delivers \
             hardware interrupts (no custom-chip model), so it would never run; \
             refusing instead of silently ignoring it"
        ),
    }
}

/// Registers `SetIntVector`/`AddIntServer`/`RemIntServer` (loud stubs)
/// and `Cause` (real). Called unconditionally from
/// [`crate::dispatch::Runtime::new`].
pub fn register_execint_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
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
    reg_exec!("SetIntVector", |ctx: &mut HandlerContext<'_, C>| {
        Err(stub_error(
            ctx,
            -162,
            "SetIntVector",
            "replacing an interrupt vector",
        ))
    });
    let vertb = Rc::new(RefCell::new(VertbServers::default()));
    let vertb_add = Rc::clone(&vertb);
    reg_exec!("AddIntServer", move |ctx: &mut HandlerContext<'_, C>| {
        if ctx.cpu.data_register(DataRegister(0)) & 0x1F != INTB_VERTB {
            return Err(stub_error(ctx, -168, "AddIntServer", "an interrupt server"));
        }
        let node = ctx.cpu.address_register(AddressRegister(1));
        vertb_add.borrow_mut().0.push(node);
        Ok(())
    });
    reg_exec!("RemIntServer", move |ctx: &mut HandlerContext<'_, C>| {
        if ctx.cpu.data_register(DataRegister(0)) & 0x1F != INTB_VERTB {
            return Err(stub_error(
                ctx,
                -174,
                "RemIntServer",
                "removing an interrupt server",
            ));
        }
        let node = ctx.cpu.address_register(AddressRegister(1));
        vertb.borrow_mut().0.retain(|&n| n != node);
        Ok(())
    });

    reg_exec!("Cause", move |ctx: &mut HandlerContext<'_, C>| {
        let node = ctx.cpu.address_register(AddressRegister(1));
        if node == 0 {
            return Err(cause_error(
                "Cause(NULL): no struct Interrupt to run".to_string(),
            ));
        }
        ctx.tasks
            .softints
            .queue(ctx.mem, node)
            .map_err(|e| cause_error(format!("Cause({node:#010x}): {e}")))?;
        // Called from inside a handler, the running drain picks it up.
        run_pending_softints(ctx)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, RuntimeError, StartConfig};
    use crate::memory::FlatMemory;

    const RTS: u16 = 0x4E75;
    const LOG_PTR: u32 = 0x1_0000;
    const RES_A5: u32 = 0x1_0010;
    const RES_A6: u32 = 0x1_0014;
    const RES_D2: u32 = 0x1_0018;
    const LOG: u32 = 0x1_0100;
    const H_LOG: u32 = 0x1_1000;
    const H_CAUSE: u32 = 0x1_1100;
    const H_CLOBBER: u32 = 0x1_1200;
    const NODE_STRIDE: u32 = 0x20;
    const NODES: u32 = 0x1_2000;
    const A5_SENTINEL: u32 = 0x5555_0005;
    const D2_SENTINEL: u32 = 0x2222_0002;

    fn node(i: u32) -> u32 {
        NODES + i * NODE_STRIDE
    }
    fn hi(v: u32) -> u16 {
        (v >> 16) as u16
    }
    fn lo(v: u32) -> u16 {
        v as u16
    }
    fn load(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        for (i, &w) in words.iter().enumerate() {
            mem.write_u16(addr + 2 * i as u32, w);
        }
    }

    /// Appends `(A1, A5, A6)` to the guest log at `*LOG_PTR`.
    fn log_words() -> Vec<u16> {
        vec![
            0x2079,
            hi(LOG_PTR),
            lo(LOG_PTR), // movea.l LOG_PTR,a0
            0x20C9,      // move.l a1,(a0)+
            0x20CD,      // move.l a5,(a0)+
            0x20CE,      // move.l a6,(a0)+
            0x23C8,
            hi(LOG_PTR),
            lo(LOG_PTR), // move.l a0,LOG_PTR
        ]
    }

    /// `Cause(node(i))`, with A6 = ExecBase.
    fn cause_words(i: u32) -> Vec<u16> {
        vec![
            0x227C,
            hi(node(i)),
            lo(node(i)),
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE),
            0x4EAE,
            (-180i16) as u16,
        ]
    }

    /// Node `i`: `NT_INTERRUPT`, priority `pri`, `is_Data` = `i`.
    fn init_node(mem: &mut FlatMemory, i: u32, pri: i8, code: u32) {
        let n = node(i);
        mem.write_u8(n + LN_TYPE, NT_INTERRUPT);
        mem.write_u8(n + LN_PRI, pri as u8);
        mem.write_u32(n + IS_DATA, i);
        mem.write_u32(n + IS_CODE, code);
    }

    /// Main program: set sentinels, `Cause(node(first))`, record A5/A6/D2.
    fn main_program(first: u32) -> Vec<u16> {
        let mut w = vec![
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE), // movea.l #exec,a6
            0x2A7C,
            hi(A5_SENTINEL),
            lo(A5_SENTINEL), // movea.l #sentinel,a5
            0x243C,
            hi(D2_SENTINEL),
            lo(D2_SENTINEL), // move.l #sentinel,d2
        ];
        w.extend(cause_words(first));
        w.extend([
            0x23CD,
            hi(RES_A5),
            lo(RES_A5),
            0x23CE,
            hi(RES_A6),
            lo(RES_A6),
            0x23C2,
            hi(RES_D2),
            lo(RES_D2),
            0x7000, // moveq #0,d0
            RTS,
        ]);
        w
    }

    fn run(
        program: &[u16],
        setup: impl FnOnce(&mut FlatMemory),
    ) -> (Result<i32, RuntimeError>, Runtime<M68kCpu>) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load(&mut mem, entry, program);
        mem.write_u32(LOG_PTR, LOG);
        let mut h = log_words();
        h.push(RTS);
        load(&mut mem, H_LOG, &h);
        setup(&mut mem);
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
        let mut out = Vec::new();
        let r = rt.run(&mut out, None);
        (r, rt)
    }

    /// The `(is_Data, A5, A6)` triples the log handlers recorded.
    fn log_entries(rt: &Runtime<M68kCpu>) -> Vec<(u32, u32, u32)> {
        let m = rt.memory();
        let end = m.read_u32(LOG_PTR);
        (LOG..end)
            .step_by(12)
            .map(|a| (m.read_u32(a), m.read_u32(a + 4), m.read_u32(a + 8)))
            .collect()
    }

    const PORT: u32 = 0x1_3000;
    const MSG: u32 = 0x1_3100;
    const RES_LOG_AT_RETURN: u32 = 0x1_001C;

    /// A `PA_SOFTINT` port at [`PORT`] whose `mp_SoftInt` is `node(0)`,
    /// and a message at [`MSG`] whose reply port is it.
    fn init_softint_port(mem: &mut FlatMemory) {
        mem.write_u8(PORT + 14, crate::execlist::PA_SOFTINT); // mp_Flags
        mem.write_u32(PORT + 16, node(0)); // mp_SoftInt
        let list = PORT + 20;
        mem.write_u32(list, list + 4); // lh_Head
        mem.write_u32(list + 4, 0); // lh_Tail
        mem.write_u32(list + 8, list); // lh_TailPred
        mem.write_u32(MSG + 14, PORT); // mn_ReplyPort
    }

    /// Sends [`MSG`] to [`PORT`] with `PutMsg` (or replies it there with
    /// `ReplyMsg`), then records how far the handler log had got when
    /// the call returned, and A5/A6.
    fn send_program(reply: bool) -> Vec<u16> {
        let mut w = vec![
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE), // movea.l #exec,a6
            0x2A7C,
            hi(A5_SENTINEL),
            lo(A5_SENTINEL), // movea.l #sentinel,a5
            0x207C,
            hi(PORT),
            lo(PORT), // movea.l #PORT,a0
            0x227C,
            hi(MSG),
            lo(MSG), // movea.l #MSG,a1
            0x4EAE,
            if reply {
                (-378i16) as u16
            } else {
                (-366i16) as u16
            }, // ReplyMsg/PutMsg
        ];
        w.extend([
            0x23F9,
            hi(LOG_PTR),
            lo(LOG_PTR),
            hi(RES_LOG_AT_RETURN),
            lo(RES_LOG_AT_RETURN), // move.l LOG_PTR,RES_LOG_AT_RETURN
            0x23CD,
            hi(RES_A5),
            lo(RES_A5),
            0x23CE,
            hi(RES_A6),
            lo(RES_A6),
            0x7000, // moveq #0,d0
            RTS,
        ]);
        w
    }

    #[test]
    fn a_message_to_a_pa_softint_port_causes_its_interrupt_before_the_call_returns() {
        for reply in [false, true] {
            let (r, rt) = run(&send_program(reply), |m| {
                init_node(m, 0, 0, H_LOG);
                init_softint_port(m);
            });
            r.expect("run");
            assert_eq!(
                log_entries(&rt),
                vec![(0, H_LOG, EXEC_LIBRARY_BASE)],
                "reply={reply}"
            );
            let m = rt.memory();
            assert_eq!(
                m.read_u32(RES_LOG_AT_RETURN),
                LOG + 12,
                "ran before the return"
            );
            assert_eq!(m.read_u32(RES_A5), A5_SENTINEL, "caller's A5 restored");
            assert_eq!(m.read_u32(RES_A6), EXEC_LIBRARY_BASE);
            // The message is queued on the port all the same.
            assert_eq!(m.read_u32(PORT + 20), MSG, "reply={reply}");
        }
    }

    #[test]
    fn disable_holds_a_cause_back_until_the_outermost_enable() {
        // Disable; Disable; Cause(node 0); [log]; Enable; [log]; Enable.
        let mut w = vec![
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE), // movea.l #exec,a6
            0x4EAE,
            (-120i16) as u16, // Disable
            0x4EAE,
            (-120i16) as u16, // Disable
        ];
        w.extend(cause_words(0));
        w.extend([0x23F9, hi(LOG_PTR), lo(LOG_PTR), hi(RES_A5), lo(RES_A5)]);
        w.extend([0x4EAE, (-126i16) as u16]); // Enable
        w.extend([0x23F9, hi(LOG_PTR), lo(LOG_PTR), hi(RES_A6), lo(RES_A6)]);
        w.extend([0x4EAE, (-126i16) as u16]); // Enable
        w.extend([0x23F9, hi(LOG_PTR), lo(LOG_PTR), hi(RES_D2), lo(RES_D2)]);
        w.extend([0x7000, RTS]);
        let (r, rt) = run(&w, |m| init_node(m, 0, 0, H_LOG));
        r.expect("run");
        let m = rt.memory();
        assert_eq!(m.read_u32(RES_A5), LOG, "not run inside Disable");
        assert_eq!(m.read_u32(RES_A6), LOG, "not run at the inner Enable");
        assert_eq!(
            m.read_u32(RES_D2),
            LOG + 12,
            "run as the outer Enable returns"
        );
    }

    #[test]
    fn an_interrupt_run_after_a_call_leaves_the_callers_registers_alone() {
        // The handler clobbers D0/D1/A0/A1/A5/A6; PutMsg's caller must
        // still see what it passed in, as real interrupts are invisible.
        let mut w = send_program(false);
        let tail = w.split_off(w.len() - 2); // moveq #0,d0; rts
        w.extend([0x23C8, hi(RES_D2), lo(RES_D2)]); // move.l a0,RES_D2
        w.extend([0x23C9, hi(LOG_PTR + 0x40), lo(LOG_PTR + 0x40)]); // move.l a1,...
        w.extend(tail);
        let (r, rt) = run(&w, |m| {
            load(
                m,
                H_CLOBBER,
                &[
                    0x7055, // moveq #$55,d0
                    0x7266, // moveq #$66,d1
                    0x91C8, // suba.l a0,a0
                    0x93C9, // suba.l a1,a1
                    0x9BCD, // suba.l a5,a5
                    0x9DCE, // suba.l a6,a6
                    RTS,
                ],
            );
            init_node(m, 0, 0, H_CLOBBER);
            init_softint_port(m);
        });
        r.expect("run");
        let m = rt.memory();
        assert_eq!(m.read_u32(RES_D2), PORT, "A0");
        assert_eq!(m.read_u32(LOG_PTR + 0x40), MSG, "A1");
        assert_eq!(m.read_u32(RES_A5), A5_SENTINEL);
        assert_eq!(m.read_u32(RES_A6), EXEC_LIBRARY_BASE);
    }

    /// The timer request of [`wait_woken_by_a_timer_softint`].
    const IOREQ: u32 = 0x1_3300;

    /// A runtime about to run: OpenDevice("timer.device"); SendIO(a 50 ms
    /// TR_ADDREQUEST whose reply port is PA_SOFTINT); Wait(0x10), with the
    /// result stored at [`RES_D2`]. The interrupt Signal()s the task with
    /// 0x10, and nothing else does: if the interrupt does not run, Wait
    /// reports a deadlock. `Wait` traps twice: the first trap runs the
    /// interrupt, and the call is then retried.
    fn wait_woken_by_a_timer_softint() -> Runtime<M68kCpu> {
        const NAME: u32 = 0x1_3200;
        const H_SIGNAL: u32 = 0x1_1300;
        let w = vec![
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE), // movea.l #exec,a6
            0x207C,
            hi(NAME),
            lo(NAME), // movea.l #NAME,a0
            0x7000,   // moveq #0,d0
            0x227C,
            hi(IOREQ),
            lo(IOREQ), // movea.l #IOREQ,a1
            0x7200,    // moveq #0,d1
            0x4EAE,
            (-444i16) as u16, // OpenDevice
            0x227C,
            hi(IOREQ),
            lo(IOREQ), // movea.l #IOREQ,a1
            0x4EAE,
            (-462i16) as u16, // SendIO
            0x7010,           // moveq #$10,d0
            0x4EAE,
            (-318i16) as u16, // Wait
            0x23C0,
            hi(RES_D2),
            lo(RES_D2), // move.l d0,RES_D2
            0x7000,
            RTS,
        ];
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load(&mut mem, entry, &w);
        crate::guestmem::write_c_string(&mut mem, NAME, b"timer.device");
        load(
            &mut mem,
            H_SIGNAL,
            &[0x7010, 0x4EAE, (-324i16) as u16, RTS], // Signal(is_Data, $10)
        );
        mem.write_u32(LOG_PTR, LOG);
        init_node(&mut mem, 0, 0, H_SIGNAL);
        init_softint_port(&mut mem);
        mem.write_u16(IOREQ + 28, 9); // io_Command = TR_ADDREQUEST
        mem.write_u32(IOREQ + 14, PORT); // mn_ReplyPort
        mem.write_u32(IOREQ + 32, 0); // tv_secs
        mem.write_u32(IOREQ + 36, 50_000); // tv_micro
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
        let task = rt.current_task();
        rt.memory_mut().write_u32(node(0) + IS_DATA, task);
        rt
    }

    #[test]
    fn a_timer_reply_to_a_pa_softint_port_runs_its_handler_before_wait_blocks() {
        let mut rt = wait_woken_by_a_timer_softint();
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("the interrupt wakes Wait");
        assert_eq!(rt.memory().read_u32(RES_D2), 0x10, "Wait's result");
        assert_eq!(rt.memory().read_u32(PORT + 20), IOREQ, "reply queued");
    }

    #[test]
    fn a_breakpoint_on_a_vector_stops_once_for_a_call_that_is_retried() {
        // The runtime rewinds the program counter to Wait's vector to
        // retry the call after the interrupt. It is the same call, and
        // its breakpoint was already reported.
        use crate::dispatch::{DebugLimits, DebugStop};
        let wait = EXEC_LIBRARY_BASE - 318;
        let mut rt = wait_woken_by_a_timer_softint();
        let mut out = Vec::new();
        let mut limits = DebugLimits {
            breakpoints: &[wait],
            budget: u64::MAX,
            deadline: None,
        };

        let stop = rt.run_debug(&mut out, None, &mut limits);
        assert_eq!(stop, Ok(DebugStop::Breakpoint { pc: wait }));

        let stop = rt.run_debug(&mut out, None, &mut limits);
        assert_eq!(stop, Ok(DebugStop::Exited(0)));
        assert_eq!(rt.memory().read_u32(RES_D2), 0x10, "Wait's result");
    }

    #[test]
    fn the_runtimes_stubs_cost_a_debugger_no_instructions() {
        // The interrupt server returns through the continuation stub,
        // which is not a guest instruction: the instruction count of a
        // run equals the number of single steps it takes.
        use crate::dispatch::{DebugLimits, DebugStop};
        let run_to_exit = |budget: u64| {
            let mut rt = wait_woken_by_a_timer_softint();
            let mut out = Vec::new();
            let (mut calls, mut counted) = (0u64, 0u64);
            loop {
                let mut limits = DebugLimits {
                    breakpoints: &[],
                    budget,
                    deadline: None,
                };
                let stop = rt.run_debug(&mut out, None, &mut limits).expect("run");
                calls += 1;
                counted += budget - limits.budget;
                if let DebugStop::Exited(_) = stop {
                    return (calls, counted);
                }
            }
        };

        let (steps, _) = run_to_exit(1);
        let (_, counted) = run_to_exit(1_000_000);

        assert_eq!(steps, counted);
    }

    #[test]
    fn a_pa_softint_port_with_a_bad_interrupt_fails_loudly() {
        let (r, _) = run(&send_program(false), |m| {
            init_node(m, 0, 0, 0); // is_Code == NULL
            init_softint_port(m);
        });
        let err = r.expect_err("a NULL is_Code can't be run").to_string();
        assert!(
            err.contains("PA_SOFTINT port") && err.contains("is_Code == NULL"),
            "{err}"
        );
    }

    #[test]
    fn single_cause_runs_handler_once_with_documented_registers() {
        let (r, rt) = run(&main_program(0), |m| init_node(m, 0, 0, H_LOG));
        r.expect("run");
        assert_eq!(log_entries(&rt), vec![(0, H_LOG, EXEC_LIBRARY_BASE)]);
        assert_eq!(
            rt.memory().read_u8(node(0) + LN_TYPE),
            NT_INTERRUPT,
            "type returns to NT_INTERRUPT after the handler is taken off the queue"
        );
    }

    #[test]
    fn caller_registers_survive_a_handler_that_trashes_a5_a6() {
        let (r, rt) = run(&main_program(0), |m| {
            let mut h = log_words();
            h.extend([
                0x2C7C, 0xDEAD, 0x0006, // movea.l #$DEAD0006,a6
                0x2A7C, 0xDEAD, 0x0005, // movea.l #$DEAD0005,a5
                0x7055, // moveq #$55,d0
                RTS,
            ]);
            load(m, H_CLOBBER, &h);
            init_node(m, 0, 0, H_CLOBBER);
        });
        r.expect("run");
        let m = rt.memory();
        assert_eq!(m.read_u32(RES_A5), A5_SENTINEL);
        assert_eq!(m.read_u32(RES_A6), EXEC_LIBRARY_BASE);
        assert_eq!(m.read_u32(RES_D2), D2_SENTINEL);
        assert_eq!(log_entries(&rt).len(), 1);
    }

    #[test]
    fn already_queued_node_is_not_queued_again() {
        let (r, rt) = run(&main_program(0), |m| {
            init_node(m, 0, 0, H_LOG);
            m.write_u8(node(0) + LN_TYPE, NT_SOFTINT); // pending already
        });
        r.expect("run");
        assert!(log_entries(&rt).is_empty());
        assert_eq!(rt.memory().read_u8(node(0) + LN_TYPE), NT_SOFTINT);
    }

    #[test]
    fn nested_cause_queues_by_priority_then_fifo_and_guards_duplicates() {
        // Node 0 (pri 0) logs, then Causes: node 1 (-32), node 2 (+32),
        // node 2 again (already pending), node 3 (0), node 4 (+16).
        // Expected order: 0, 2 (+32), 4 (+16), 3 (0), 1 (-32).
        let (r, rt) = run(&main_program(0), |m| {
            let mut h = log_words();
            for i in [1, 2, 2, 3, 4] {
                h.extend(cause_words(i));
            }
            h.push(RTS);
            load(m, H_CAUSE, &h);
            init_node(m, 0, 0, H_CAUSE);
            init_node(m, 1, -32, H_LOG);
            init_node(m, 2, 32, H_LOG);
            init_node(m, 3, 0, H_LOG);
            init_node(m, 4, 16, H_LOG);
        });
        r.expect("run");
        let order: Vec<u32> = log_entries(&rt).iter().map(|e| e.0).collect();
        assert_eq!(order, vec![0, 2, 4, 3, 1]);
        let m = rt.memory();
        assert_eq!(m.read_u32(RES_A5), A5_SENTINEL);
        assert_eq!(m.read_u32(RES_A6), EXEC_LIBRARY_BASE);
        for i in 0..5 {
            assert_eq!(m.read_u8(node(i) + LN_TYPE), NT_INTERRUPT);
        }
    }

    #[test]
    fn same_level_runs_fifo() {
        let (r, rt) = run(&main_program(0), |m| {
            let mut h = log_words();
            for i in [3, 1, 2] {
                h.extend(cause_words(i));
            }
            h.push(RTS);
            load(m, H_CAUSE, &h);
            init_node(m, 0, 0, H_CAUSE);
            for i in 1..4 {
                init_node(m, i, 0, H_LOG);
            }
        });
        r.expect("run");
        let order: Vec<u32> = log_entries(&rt).iter().map(|e| e.0).collect();
        assert_eq!(order, vec![0, 3, 1, 2]);
    }

    #[test]
    fn priority_levels_truncate_and_reject_out_of_range() {
        assert_eq!(level_for_priority(-128), None);
        assert_eq!(level_for_priority(-33), None);
        assert_eq!(level_for_priority(-32), Some(0));
        assert_eq!(level_for_priority(-20), Some(0));
        assert_eq!(level_for_priority(-16), Some(1));
        assert_eq!(level_for_priority(15), Some(2));
        assert_eq!(level_for_priority(16), Some(3));
        assert_eq!(level_for_priority(32), Some(4));
        assert_eq!(level_for_priority(33), None);
        assert_eq!(level_for_priority(127), None);
    }

    fn cause_error_message(r: Result<i32, RuntimeError>) -> String {
        match r {
            Err(RuntimeError::Dispatch(DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                message,
            })) => {
                assert_eq!((library.as_str(), lvo), ("exec.library", -180));
                assert_eq!(handler_name, "Cause");
                message
            }
            other => panic!("expected HandlerFailed from Cause, got {other:?}"),
        }
    }

    #[test]
    fn null_is_code_is_rejected_and_node_left_untouched() {
        let (r, rt) = run(&main_program(0), |m| init_node(m, 0, 0, 0));
        let msg = cause_error_message(r);
        assert!(msg.contains("is_Code == NULL"), "{msg}");
        assert_eq!(rt.memory().read_u8(node(0) + LN_TYPE), NT_INTERRUPT);
    }

    #[test]
    fn cause_null_is_rejected_without_writing_low_memory() {
        let cause_null = [
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE),
            0x93C9, // suba.l a1,a1
            0x4EAE,
            (-180i16) as u16,
            RTS,
        ];
        let (r, rt) = run(&cause_null, |_| {});
        let msg = cause_error_message(r);
        assert!(msg.contains("Cause(NULL)"), "{msg}");
        // Baseline: the same low memory after a run that does nothing.
        let (r0, rt0) = run(&[RTS], |_| {});
        r0.expect("baseline run");
        for a in 0..0x40 {
            assert_eq!(
                rt.memory().read_u8(a),
                rt0.memory().read_u8(a),
                "byte {a:#x}"
            );
        }
    }

    #[test]
    fn handler_that_recauses_its_own_node_runs_twice_and_terminates() {
        // Handler: log; if flag == 0 { flag += 1; Cause(self) }; rts.
        const FLAG: u32 = 0x1_0F00;
        let (r, rt) = run(&main_program(0), |m| {
            let recause_len = 6 + 2 * cause_words(0).len() as u16;
            let mut h = log_words();
            h.extend([0x4AB9, hi(FLAG), lo(FLAG)]); // tst.l FLAG
            h.push(0x6600 | recause_len); // bne.s over
            h.extend([0x52B9, hi(FLAG), lo(FLAG)]); // addq.l #1,FLAG
            h.extend(cause_words(0));
            h.push(RTS);
            load(m, H_CAUSE, &h);
            init_node(m, 0, 0, H_CAUSE);
        });
        r.expect("run");
        let m = rt.memory();
        assert_eq!(m.read_u32(FLAG), 1);
        assert_eq!(log_entries(&rt).len(), 2, "handler ran exactly twice");
        assert_eq!(m.read_u8(node(0) + LN_TYPE), NT_INTERRUPT);
        assert_eq!(m.read_u32(RES_A5), A5_SENTINEL);
    }

    #[test]
    fn second_top_level_cause_after_a_completed_drain_works() {
        let mut program = main_program(0);
        program.truncate(program.len() - 2); // drop `moveq #0,d0; rts`
        program.extend(cause_words(0));
        program.extend([0x7000, RTS]);
        let (r, rt) = run(&program, |m| init_node(m, 0, 0, H_LOG));
        r.expect("run");
        assert_eq!(log_entries(&rt).len(), 2);
        assert_eq!(rt.memory().read_u32(RES_A6), EXEC_LIBRARY_BASE);
    }

    #[test]
    fn out_of_range_priority_is_rejected_and_boundaries_accepted() {
        for pri in [33i8, -33] {
            let (r, rt) = run(&main_program(0), |m| init_node(m, 0, pri, H_LOG));
            let msg = cause_error_message(r);
            assert!(msg.contains(&format!("ln_Pri {pri}")), "{msg}");
            assert_eq!(rt.memory().read_u8(node(0) + LN_TYPE), NT_INTERRUPT);
        }
        for pri in [32i8, -32] {
            let (r, rt) = run(&main_program(0), |m| init_node(m, 0, pri, H_LOG));
            r.expect("boundary priority accepted");
            assert_eq!(log_entries(&rt).len(), 1);
        }
    }

    fn stub_message(lvo: i16, intnum: u16) -> String {
        let program = [
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE),
            0x7000 | intnum,
            0x4EAE,
            lvo as u16,
            RTS,
        ];
        match run(&program, |_| {}).0 {
            Err(RuntimeError::Dispatch(DispatchError::HandlerFailed {
                library,
                lvo: l,
                message,
                ..
            })) => {
                assert_eq!(library, "exec.library");
                assert_eq!(l, i32::from(lvo));
                message
            }
            other => panic!("expected HandlerFailed, got {other:?}"),
        }
    }

    #[test]
    fn add_int_server_stub_names_the_interrupt() {
        let msg = stub_message(-168, 3);
        assert!(msg.contains("AddIntServer(INTB_PORTS (3)"), "{msg}");
        assert!(msg.contains("never delivers hardware interrupts"), "{msg}");
    }

    #[test]
    fn rem_int_server_stub_names_the_interrupt() {
        let msg = stub_message(-174, 3);
        assert!(msg.contains("RemIntServer(INTB_PORTS (3)"), "{msg}");
    }

    #[test]
    fn add_and_rem_int_server_accept_vertb_instead_of_refusing() {
        // Issue #178: ixemul.library's OpenLibrary unconditionally adds
        // a VERTB server, so VERTB must not be refused the way every
        // other INTB_* still is (see the previous two tests).
        let program = [
            0x2C7C,
            hi(EXEC_LIBRARY_BASE),
            lo(EXEC_LIBRARY_BASE),
            0x7005, // moveq #INTB_VERTB,d0
            0x4EAE,
            -168i16 as u16, // jsr AddIntServer(a6)
            0x7005,         // moveq #INTB_VERTB,d0
            0x4EAE,
            -174i16 as u16, // jsr RemIntServer(a6)
            RTS,
        ];
        run(&program, |_| {}).0.expect("VERTB must be accepted");
    }

    #[test]
    fn set_int_vector_stub_names_the_interrupt() {
        let msg = stub_message(-162, 15);
        assert!(msg.contains("SetIntVector(INTB_NMI (15)"), "{msg}");
    }
}
