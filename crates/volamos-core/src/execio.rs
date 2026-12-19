//! Exec device I/O: `OpenDevice`/`CloseDevice`/`DoIO`/`SendIO`/`WaitIO`/
//! `CheckIO`/`AbortIO`, the six standard device vectors, and the registry
//! of host-implemented devices they dispatch to (issue #461).
//!
//! # The device registry
//!
//! A host device is a [`DeviceDriver`]: its name, its base address, and
//! the functions that do its work (`open`, `close`, `begin_io`,
//! `abort_io`, `wait_io`). [`register_device`] adds one to the
//! [`DeviceRegistry`] and plants the six standard vectors every Exec
//! device has below its base (NDK 3.2 `exec/libraries.i`/`exec/io.i`):
//!
//! | LVO | vector | here |
//! | --- | --- | --- |
//! | -6 | `LIB_OPEN` | the driver's `open` (`A1` ioreq, `D0` unit, `D1` flags) |
//! | -12 | `LIB_CLOSE` | the driver's `close`; `D0` = 0, no segment list to unload |
//! | -18 | `LIB_EXPUNGE` | `D0` = 0: a host device is never expunged |
//! | -24 | `LIB_EXTFUNC` | `D0` = 0 ("for future expansion - must return zero") |
//! | -30 | `DEV_BEGINIO` | [`begin_io`], the same path `DoIO`/`SendIO` take |
//! | -36 | `DEV_ABORTIO` | the driver's `abort_io` |
//!
//! The `-30` vector is what amiga.lib's `BeginIO()` jumps through
//! (`move.l IO_DEVICE(a1),a6; jsr DEV_BEGINIO(a6)`, the `BEGINIO` macro in
//! `exec/io.i`), so it must be real: devsoak's `SUBMIT_QUICK` path
//! (`ops.c`, `op_do_sync`) is exactly that call with `IOF_QUICK` set.
//! A device's own extra vectors (`timer.device`'s `AddTime`..`GetSysTime`
//! at `-42`.., `console.device`'s `RawKeyConvert`) are registered by its
//! own module, past these six.
//!
//! `OpenDevice` finds a driver by name, exec's `DoIO`/`SendIO`/`WaitIO`/
//! `AbortIO` and the vectors by `io_Device`. A request whose `io_Device`
//! is no registered device is a guest bug (it never opened, or it was
//! closed): real exec would jump through whatever that pointer holds, so
//! this fails the run loudly, naming the call and the request, rather
//! than answering `IOERR_NOCMD` as it used to.
//!
//! Exec's `DoIO`/`SendIO` call the driver directly rather than through
//! the guest-visible `-30` vector, so a guest that `SetFunction`s a
//! device's `BeginIO` patches only direct callers of the vector. No
//! program seen so far patches a host device.
//!
//! # Devices loaded from disk
//!
//! A device `OpenDevice` loaded from `DEVS:` (`crate::execlib::open_device`)
//! has no driver of its own: [`driver_for`] makes one whose `BeginIO` is
//! [`guest_begin_io`], which calls the device's own `BeginIO` vector (`-30`)
//! on the caller's stack, and `AbortIO` calls the `-36` vector. The device
//! completes or keeps the request exactly as it would on real exec, and
//! replies with `ReplyMsg` from wherever it likes. `DoIO`'s wait cannot be
//! done in the continuation after the vector returns (a continuation cannot
//! block: its `trap_pc` is the continuation stub), so when the request is
//! neither quick nor replied the continuation records the task as a waiter
//! and pushes `DoIO`'s own trap address as one more return address: the
//! post-dispatch `rts` then re-enters `DoIO` with the stack as it was on
//! entry, and that second `DoIO` finds the waiter and waits in the usual way.
//!
//! # The I/O model: complete at once, reply at once
//!
//! Exec's contract (NDK 3.2 `exec.doc`, `DoIO`/`SendIO`/`WaitIO`/
//! `CheckIO`/`AbortIO`; `amiga.lib/BeginIO`):
//!
//! - `DoIO` sets `io_Flags` to `IOF_QUICK` and calls the device's
//!   `BeginIO`; if the device left `IOF_QUICK` set it completed the
//!   request inline and posted no message, otherwise `DoIO` `WaitIO`s.
//! - `SendIO` sets `io_Flags` to 0 first, so the device must reply.
//!   amiga.lib's `BeginIO` leaves `io_Flags` as the caller set it.
//! - "Active requests have type `NT_MESSAGE`. Requests that have been
//!   replied have type `NT_REPLYMSG`" (`DoIO`). `CheckIO` answers from
//!   exactly that: done if `IOF_QUICK` is still set or `ln_Type` is
//!   `NT_REPLYMSG`.
//! - `WaitIO` returns at once for a quick request, otherwise waits on the
//!   reply port's signal until the request is replied, then `Remove`s it
//!   from the port.
//! - `AbortIO` asks the device; a request that already completed is left
//!   alone ("If a request has already completed when AbortIO() is
//!   called, no action is taken").
//!
//! volamos follows that literally. [`begin_io`] marks the request
//! `NT_MESSAGE` and hands it to the driver, which either finishes it now
//! ([`BeginIo::Done`]) or keeps it ([`BeginIo::Pending`], with
//! `IOF_QUICK` cleared). A request finished now whose caller did not ask
//! for quick I/O is replied at once, through the same `PutMsg` +
//! port-signal path `ReplyMsg` uses ([`reply_io_request`]: the reply port
//! is signalled, a task waiting on it is woken, a `PA_SOFTINT` port's
//! interrupt is `Cause`d, issue #463). A kept request is replied by the
//! driver when it completes (a `TR_ADDREQUEST` when its time comes) or is
//! aborted.
//!
//! ## Why the reply is not deferred
//!
//! The stage-1 design for issue #461 proposed doing the work at once but
//! holding every reply in a queue until some other task had run, because
//! a worker looping `SendIO` x N, `WaitPort`, `GetMsg` against a device
//! that completes inline never blocks: its `WaitPort` always finds a
//! message. Before PR #484 nothing could take the CPU from such a task,
//! so devsoak's main task (its 250 ms status timer, the run duration,
//! the watchdog) would never run again.
//!
//! PR #484 made the scheduler preempt: a task that keeps the CPU past an
//! 80 ms quantum while another task of equal or higher priority is ready
//! is switched out, and a due timer or `Delay` that wakes a
//! higher-priority task switches at once (`crate::dispatch::Runtime::run`,
//! `StopReason::Preempted`). That covers the busy worker exactly as real
//! exec does -- a real `ramdrive.device` or any other driver that
//! completes inside `BeginIO` behaves the same way, and real exec relies
//! on the quantum too. With that, every reason for the deferral is gone,
//! and it would cost semantics real exec does not have:
//!
//! - **Flush ordering** (devsoak `invariant.c`, "flush-gate": a `CMD_FLUSH`
//!   reply must never reach the port before a read queued ahead of it).
//!   Inline replies arrive in submission order, which is the order the
//!   test wants.
//! - **`CheckIO`/`AbortIO` on in-flight requests** (devsoak `worker.c`'s
//!   AbortIO probe on a random active slot, `removable.c`). The probe
//!   accepts a request that has already completed; `AbortIO` of one is a
//!   no-op here as it is on real hardware. Requests that genuinely stay
//!   in flight -- a timer request, and in PR B a `TD_ADDCHANGEINT` or a
//!   request gated by `CMD_STOP` (devsoak's "stop-gates" pin, `CheckIO`
//!   right after `SendIO` must say "not done") -- are [`BeginIo::Pending`]
//!   with the driver, which is what makes `CheckIO` say 0 for them.
//! - **No hidden state**: with no queue between "done" and "replied", a
//!   request's `ln_Type`/`io_Flags` and its reply port tell the whole
//!   story, exactly the fields the exec autodocs say `CheckIO`/`WaitIO`
//!   read. A deferral queue would have to be drained at every blocking
//!   call and on task exit, and the issuer's own `CheckIO` would see
//!   "in progress" for work that had already landed.
//!
//! No concrete case was found that needs the deferral, so there is none.
//!
//! ## Blocking inside a call
//!
//! A call that has to wait blocks its task and is re-trapped from scratch
//! when the task runs again (`crate::taskswitch`'s re-trap model). A
//! driver's `begin_io` may block the caller that way for a request it
//! completes quickly but not instantly (`timer.device`'s `TR_ADDREQUEST`
//! sent with `IOF_QUICK`), returning [`BeginIo::Blocked`]. Its re-trap
//! goes through `begin_io` again from the top, so the driver's
//! `begin_io` must be idempotent for a request it blocked on:
//! `timer.device`'s is, because `crate::dosdate::block_current_for`
//! remembers the deadline. For a request the driver kept instead
//! ([`BeginIo::Pending`]), `DoIO` and `WaitIO` record the task as a
//! waiter on it (`crate::exectask::PendingTimers::set_waiter`) before
//! blocking, so their re-trap finishes the wait instead of sending the
//! request again.
//!
//! A driver's `wait_io` decides how a task waits for one of its kept
//! requests. [`wait_for_reply`] is the generic one, real `WaitIO`'s
//! `Wait(1 << mp_SigBit)` loop; `timer.device` has its own, which sleeps
//! to the request's deadline (issue #295, see `crate::exectask`).

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable};
use crate::execlist::{LN_TYPE, MN_REPLYPORT, NT_MESSAGE, NT_REPLYMSG};
use crate::exectask::{TC_SIGRECVD, TC_SIGWAIT};
use crate::lvos::exec::EXEC_LVOS;
use crate::memory::AddressSpace;
use crate::taskswitch::TaskScheduler;

/// `struct IORequest.io_Device` byte offset (`io_Message` is 20 bytes:
/// `mn_Node` 14 + `mn_ReplyPort` 4 + `mn_Length` 2).
pub(crate) const IO_DEVICE_OFFSET: u32 = 20;
/// `struct IORequest.io_Unit`: `APTR`, offset 24.
pub(crate) const IO_UNIT_OFFSET: u32 = 24;
/// `struct IORequest.io_Command` byte offset (`UWORD`).
pub(crate) const IO_COMMAND_OFFSET: u32 = 28;
/// `struct IORequest.io_Flags` byte offset (`UBYTE`).
pub(crate) const IO_FLAGS_OFFSET: u32 = 30;
/// `struct IORequest.io_Error` byte offset (`BYTE`); 32 bytes is
/// `sizeof(struct IORequest)`.
pub(crate) const IO_ERROR_OFFSET: u32 = 31;

/// `IOF_QUICK` (`exec/io.h`, `IOB_QUICK` = 0): "complete IO quickly".
pub(crate) const IOF_QUICK: u8 = 1;

/// `IOERR_OPENFAIL` (`exec/errors.h`): "device/unit failed to open".
pub(crate) const IOERR_OPENFAIL: i8 = -1;
/// `IOERR_ABORTED` (`exec/errors.h`): "request terminated early [after
/// AbortIO()]".
pub(crate) const IOERR_ABORTED: i8 = -2;
/// `IOERR_NOCMD` (`exec/errors.h`): "command not supported by device".
pub(crate) const IOERR_NOCMD: i8 = -3;

/// `LIB_OPEN`..`LIB_EXTFUNC` (`exec/libraries.i`) and `DEV_BEGINIO`/
/// `DEV_ABORTIO` (`exec/io.i`): the six vectors below every device base.
const LVO_OPEN: i32 = -6;
const LVO_CLOSE: i32 = -12;
const LVO_EXPUNGE: i32 = -18;
const LVO_EXTFUNC: i32 = -24;
pub(crate) const LVO_BEGINIO: i32 = -30;
pub(crate) const LVO_ABORTIO: i32 = -36;

/// What a driver did with a request it was handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BeginIo {
    /// Finished; `io_Error` (and anything else the command returns) is
    /// written. [`begin_io`] replies it unless the caller asked for quick
    /// I/O and the driver left `IOF_QUICK` set.
    Done,
    /// Kept: still in progress, `IOF_QUICK` cleared. The driver replies it
    /// later ([`reply_io_request`]) when it completes or is aborted.
    Pending,
    /// The calling task blocked (the re-trap model, see the module doc):
    /// the caller must return at once without touching the CPU, whose
    /// registers now belong to another task.
    Blocked,
}

/// One step of waiting for a kept request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitStep {
    /// The task blocked; the call is re-trapped later.
    Blocked,
    /// The request has been replied. `waited` says whether this call
    /// slept for it (so the port's signal bit is the one its reply set,
    /// and is consumed as real `Wait` would).
    Done { waited: bool },
}

/// Which library call reached a driver, for its error messages.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IoCall {
    pub library: &'static str,
    pub lvo: i32,
    pub name: &'static str,
    /// Set for exec's `DoIO` only, which waits for the request whatever
    /// the device does, so a device may complete it synchronously.
    pub waits: bool,
}

impl IoCall {
    const fn exec(lvo: i32, name: &'static str) -> Self {
        Self {
            library: "exec.library",
            lvo,
            name,
            waits: false,
        }
    }

    /// Whether this is exec's `DoIO` -- see [`Self::waits`].
    pub(crate) fn is_do_io(&self) -> bool {
        self.waits
    }

    /// A [`DispatchError::HandlerFailed`] naming this call.
    pub(crate) fn fail(&self, message: String) -> DispatchError {
        DispatchError::HandlerFailed {
            library: self.library.to_string(),
            lvo: self.lvo,
            handler_name: self.name.to_string(),
            message,
        }
    }
}

/// A device's `Open`: `ioreq`, unit, flags. Returns the `io_Error` to
/// report (0 on success, when the driver has filled in `io_Device`/
/// `io_Unit`).
pub(crate) type OpenFn<C> =
    fn(&mut HandlerContext<'_, C>, u32, u32, u32) -> Result<i8, DispatchError>;
/// A device's `Close` of `ioreq`.
pub(crate) type CloseFn<C> = fn(&mut HandlerContext<'_, C>, u32) -> Result<(), DispatchError>;
/// A device's `BeginIO` of `ioreq`.
pub(crate) type BeginIoFn<C> =
    fn(&mut HandlerContext<'_, C>, u32, IoCall) -> Result<BeginIo, DispatchError>;
/// A device's `AbortIO` of `ioreq`; returns `D0`.
pub(crate) type AbortIoFn<C> = fn(&mut HandlerContext<'_, C>, u32) -> Result<u32, DispatchError>;
/// How a task waits for one of the device's kept requests to be replied.
pub(crate) type WaitIoFn<C> =
    fn(&mut HandlerContext<'_, C>, u32, IoCall) -> Result<WaitStep, DispatchError>;

/// A host-implemented Exec device. See the module doc.
pub(crate) struct DeviceDriver<C: Cpu> {
    /// The name `OpenDevice` matches (ASCII case-insensitively, as this
    /// runtime always has).
    pub name: &'static str,
    /// The device base: what `io_Device` holds once a request is open.
    pub base: u32,
    pub open: OpenFn<C>,
    pub close: CloseFn<C>,
    pub begin_io: BeginIoFn<C>,
    pub abort_io: AbortIoFn<C>,
    /// Usually [`wait_for_reply`].
    pub wait_io: WaitIoFn<C>,
}

impl<C: Cpu> Clone for DeviceDriver<C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C: Cpu> Copy for DeviceDriver<C> {}

/// Every host device, looked up by base and by name. Built once in
/// [`crate::dispatch::Runtime::new`] and read-only afterwards.
pub struct DeviceRegistry<C: Cpu> {
    drivers: Vec<DeviceDriver<C>>,
}

impl<C: Cpu> Default for DeviceRegistry<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Cpu> DeviceRegistry<C> {
    pub fn new() -> Self {
        Self {
            drivers: Vec::new(),
        }
    }

    /// The driver whose base is `base` (a request's `io_Device`).
    pub(crate) fn by_base(&self, base: u32) -> Option<DeviceDriver<C>> {
        self.drivers.iter().find(|d| d.base == base).copied()
    }

    /// The driver called `name`.
    pub(crate) fn by_name(&self, name: &[u8]) -> Option<DeviceDriver<C>> {
        self.drivers
            .iter()
            .find(|d| name.eq_ignore_ascii_case(d.name.as_bytes()))
            .copied()
    }
}

/// Adds `driver` to `devices` and plants its six standard vectors (see
/// the module doc). The device's base must already hold its
/// `struct Device` header (`crate::dispatch::Runtime::new` writes it).
pub(crate) fn register_device<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    devices: &mut DeviceRegistry<C>,
    driver: DeviceDriver<C>,
) {
    assert!(
        devices.by_base(driver.base).is_none() && devices.by_name(driver.name.as_bytes()).is_none(),
        "{} registered twice",
        driver.name
    );
    devices.drivers.push(driver);
    let (base, name) = (driver.base, driver.name);
    table.register(
        mem,
        base,
        LVO_OPEN,
        name,
        "Open",
        move |ctx: &mut HandlerContext<'_, C>| {
            let ioreq = ctx.cpu.address_register(AddressRegister(1));
            let unit = ctx.cpu.data_register(DataRegister(0));
            let flags = ctx.cpu.data_register(DataRegister(1));
            let error = (driver.open)(ctx, ioreq, unit, flags)?;
            ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, error as u8);
            ctx.cpu
                .set_data_register(DataRegister(0), error as i32 as u32);
            Ok(())
        },
    );
    table.register(
        mem,
        base,
        LVO_CLOSE,
        name,
        "Close",
        move |ctx: &mut HandlerContext<'_, C>| {
            let ioreq = ctx.cpu.address_register(AddressRegister(1));
            (driver.close)(ctx, ioreq)?;
            ctx.cpu.set_data_register(DataRegister(0), 0);
            Ok(())
        },
    );
    for (lvo, vector) in [(LVO_EXPUNGE, "Expunge"), (LVO_EXTFUNC, "ExtFunc")] {
        table.register(
            mem,
            base,
            lvo,
            name,
            vector,
            |ctx: &mut HandlerContext<'_, C>| {
                ctx.cpu.set_data_register(DataRegister(0), 0);
                Ok(())
            },
        );
    }
    table.register(
        mem,
        base,
        LVO_BEGINIO,
        name,
        "BeginIO",
        move |ctx: &mut HandlerContext<'_, C>| {
            let ioreq = ctx.cpu.address_register(AddressRegister(1));
            let call = IoCall {
                library: name,
                lvo: LVO_BEGINIO,
                name: "BeginIO",
                waits: false,
            };
            begin_io(ctx, ioreq, call).map(|_| ())
        },
    );
    table.register(
        mem,
        base,
        LVO_ABORTIO,
        name,
        "AbortIO",
        move |ctx: &mut HandlerContext<'_, C>| {
            let ioreq = ctx.cpu.address_register(AddressRegister(1));
            let result = (driver.abort_io)(ctx, ioreq)?;
            ctx.cpu.set_data_register(DataRegister(0), result);
            Ok(())
        },
    );
}

/// The driver for `ioreq`'s `io_Device`, or a loud error naming `call`.
fn driver_for<C: Cpu + 'static>(
    ctx: &HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<DeviceDriver<C>, DispatchError> {
    let device = ctx.mem.read_u32(ioreq + IO_DEVICE_OFFSET);
    if loaded_device(ctx, device) {
        return Ok(guest_driver(device));
    }
    ctx.devices.by_base(device).ok_or_else(|| {
        call.fail(format!(
            "request {ioreq:#010x} (command {}) has io_Device {device:#010x}, which is not an \
             open device: it was never opened, its OpenDevice failed, or it was closed",
            ctx.mem.read_u16(ioreq + IO_COMMAND_OFFSET)
        ))
    })
}

/// Whether `base` is a device loaded from disk (or added with `AddDevice`):
/// one whose vectors are guest code ([`crate::execlib::open_device`]).
fn loaded_device<C: Cpu>(ctx: &HandlerContext<'_, C>, base: u32) -> bool {
    ctx.registry
        .loaded_library_by_base(base)
        .is_some_and(|key| key.starts_with(crate::execlib::DEVICE_KEY_PREFIX))
}

/// The driver for a loaded device: its work is done by calling the device's
/// own `BeginIO` (`base - 30`) and `AbortIO` (`base - 36`) vectors, and
/// requests are waited for like any kept request ([`wait_for_reply`]). `Open`
/// and `Close` never come through here
/// ([`crate::execlib::open_device`]/[`crate::execlib::begin_close_device`]).
fn guest_driver<C: Cpu + 'static>(base: u32) -> DeviceDriver<C> {
    DeviceDriver {
        name: "loaded device",
        base,
        open: |_, _, _, _| Ok(IOERR_OPENFAIL),
        close: |_, _| Ok(()),
        begin_io: guest_begin_io::<C>,
        // `abort_io_handler` calls a loaded device's vector itself, since
        // it must trampoline; nothing else asks a driver to abort.
        abort_io: |_, ioreq| {
            Err(IoCall::exec(-480, "AbortIO").fail(format!(
                "request {ioreq:#010x}: a loaded device's AbortIO is a guest vector, not a driver function"
            )))
        },
        wait_io: wait_for_reply::<C>,
    }
}

/// Calls a loaded device's `BeginIO` vector with `A1` = the request and `A6`
/// = the device, on the caller's own stack and task, as exec's `DoIO` and
/// `SendIO` do. The device decides everything after that: it completes the
/// request inline (leaving `IOF_QUICK` set if the caller asked for it) or
/// replies it later, from wherever it likes, with `ReplyMsg`. So this
/// returns [`BeginIo::Blocked`] -- the caller has nothing more to do to the
/// request or the CPU -- and the continuation after the vector's `RTS` finishes the call.
///
/// `DoIO` then waits unless the device left the request quick. That wait can
/// block, which a continuation cannot (its `trap_pc` is the continuation
/// stub), so the continuation arranges for the call itself to run again:
/// it records the task as waiting on the request, as `DoIO`'s own
/// re-trap protocol does, and pushes `DoIO`'s stub address as one more
/// return address, so the post-dispatch `rts` re-enters the `DoIO` trap with
/// the stack as it was on entry. That second `DoIO` finds the waiter and goes
/// straight to `WaitIO`'s body.
fn guest_begin_io<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<BeginIo, DispatchError> {
    let base = ctx.mem.read_u32(ioreq + IO_DEVICE_OFFSET);
    let caller_a6 = ctx.cpu.address_register(AddressRegister(6));
    let retrap_pc = ctx.trap_pc;
    let waits = call.is_do_io();
    ctx.cpu.set_address_register(AddressRegister(1), ioreq);
    ctx.cpu.set_address_register(AddressRegister(6), base);
    ctx.continuations.trampoline(
        ctx.cpu,
        ctx.mem,
        base.wrapping_sub(30),
        move |ctx: &mut HandlerContext<'_, C>| {
            ctx.cpu.set_address_register(AddressRegister(1), ioreq);
            ctx.cpu.set_address_register(AddressRegister(6), caller_a6);
            if !waits {
                return Ok(());
            }
            // Done inline: still quick, or replied before BeginIO returned
            // (not quick, but already `NT_REPLYMSG`). Real `WaitIO` checks
            // `ln_Type` first, takes the reply off the port and leaves the
            // port's signal bit as it found it; going through `wait_io`'s
            // re-trap would clear that bit as if this call had slept.
            if ctx.mem.read_u8(ioreq + IO_FLAGS_OFFSET) & IOF_QUICK != 0
                || ctx.mem.read_u8(ioreq + LN_TYPE) == NT_REPLYMSG
            {
                take_reply_off_port(ctx.mem, ioreq);
                let error = ctx.mem.read_u8(ioreq + IO_ERROR_OFFSET) as i8;
                ctx.cpu
                    .set_data_register(DataRegister(0), error as i32 as u32);
                return Ok(());
            }
            ctx.timers.set_waiter(ctx.current_task, ioreq);
            let sp = ctx.cpu.address_register(AddressRegister(7)).wrapping_sub(4);
            ctx.mem.write_u32(sp, retrap_pc);
            ctx.cpu.set_address_register(AddressRegister(7), sp);
            Ok(())
        },
    );
    Ok(BeginIo::Blocked)
}

/// Hands `ioreq` to its device (the `BeginIO` every submission path
/// shares: exec's `DoIO`/`SendIO` and the `-30` vector). Marks it active
/// (`NT_MESSAGE`, `exec.doc` `DoIO`), and replies it if the driver
/// finished it but the request was not quick. `io_Flags` is whatever the
/// caller set.
pub(crate) fn begin_io<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<BeginIo, DispatchError> {
    let driver = driver_for(ctx, ioreq, call)?;
    ctx.mem.write_u8(ioreq + LN_TYPE, NT_MESSAGE);
    let outcome = (driver.begin_io)(ctx, ioreq, call)?;
    let flags = ctx.mem.read_u8(ioreq + IO_FLAGS_OFFSET);
    match outcome {
        BeginIo::Done if flags & IOF_QUICK == 0 => reply_io_request(ctx.mem, ctx.tasks, ioreq),
        // A kept request is not quick: clearing it is this call's job,
        // not the driver's.
        BeginIo::Pending => ctx
            .mem
            .write_u8(ioreq + IO_FLAGS_OFFSET, flags & !IOF_QUICK),
        BeginIo::Done | BeginIo::Blocked => {}
    }
    Ok(outcome)
}

/// Replies a completed request the way a device's `ReplyMsg` does: onto
/// its `mn_ReplyPort` as `NT_REPLYMSG`, then the port's arrival action
/// (signal its task, or `Cause` a `PA_SOFTINT` port's interrupt), with
/// whatever `io_Error` the request already holds. A request with no
/// reply port is only marked `NT_REPLYMSG`, as `ReplyMsg` marks a message
/// it has nowhere to send (see [`crate::execlist`]), so `CheckIO`/
/// `WaitIO` still see it done.
pub(crate) fn reply_io_request<M: AddressSpace + ?Sized>(
    mem: &mut M,
    tasks: &mut TaskScheduler,
    ioreq: u32,
) {
    let reply_port = mem.read_u32(ioreq + MN_REPLYPORT);
    if reply_port == 0 {
        mem.write_u8(ioreq + LN_TYPE, NT_REPLYMSG);
        return;
    }
    crate::execlist::put_msg_impl(mem, reply_port, ioreq, NT_REPLYMSG);
    crate::execlist::signal_port_task(mem, tasks, reply_port);
}

/// Whether `ioreq` is finished by `CheckIO`'s rule: still `IOF_QUICK`
/// (completed inline, never replied), or replied (`NT_REPLYMSG`).
fn is_complete<M: AddressSpace + ?Sized>(mem: &M, ioreq: u32) -> bool {
    mem.read_u8(ioreq + IO_FLAGS_OFFSET) & IOF_QUICK != 0
        || mem.read_u8(ioreq + LN_TYPE) == NT_REPLYMSG
}

/// `exec.library`'s `OpenDevice` (LVO -444: `A0` = device name, `D0` =
/// unit, `A1` = `struct IORequest*`, `D1` = flags). `D0` = `io_Error`.
///
/// Calls the named device's `Open`; a name that is not one of ours is looked
/// for on disk, `DEVS:<name>` ([`crate::execlib::open_device`]), and fails
/// with `IOERR_OPENFAIL`, "device/unit failed to open", what real exec
/// reports for a device it cannot find. `timer.device` and
/// `console.device`'s library unit open (see their drivers); every other
/// device is one this runtime genuinely can't back (a console window, a
/// serial port...), the same "no real handler processes" scope boundary
/// `crate::dospkt`'s `DoPkt` and `crate::dosdevproc`'s `GetDeviceProc`
/// draw for `dos.library`. Found missing while running the real
/// Workbench 3.1.4 `C:/Date` binary and the real `PhxAss` assembler,
/// which treats a failed `timer.device` open as fatal.
fn open_device_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name =
        crate::guestmem::read_c_string(ctx.mem, ctx.cpu.address_register(AddressRegister(0)));
    let unit = ctx.cpu.data_register(DataRegister(0));
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    let flags = ctx.cpu.data_register(DataRegister(1));
    // The request starts out as exec leaves it before calling the
    // device's Open (AROS `rom/exec/opendevice.c`): no error, the caller's
    // flags, and replied -- so CheckIO/WaitIO on a request that was opened
    // but never sent say "done" at once.
    ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, 0);
    ctx.mem.write_u8(ioreq + IO_FLAGS_OFFSET, flags as u8);
    ctx.mem.write_u8(ioreq + LN_TYPE, NT_REPLYMSG);
    let error = match ctx.devices.by_name(&name) {
        Some(driver) => (driver.open)(ctx, ioreq, unit, flags)?,
        // Not one of ours: a device on disk (issue #629), whose load, init
        // and `Open` are a state machine of guest calls that finishes the
        // call, `D0` and `io_Error` and all.
        None => match crate::execlib::open_device(
            ctx,
            &String::from_utf8_lossy(&name),
            unit,
            ioreq,
            flags,
        )? {
            crate::execlib::DeviceOpen::Started => return Ok(()),
            crate::execlib::DeviceOpen::NotFound => IOERR_OPENFAIL,
        },
    };
    if error != 0 {
        // A failed open leaves no device behind: I/O on the request then
        // fails loudly here (see `driver_for`), and `CloseDevice` of it is
        // the harmless no-op exec.doc promises ("safe to CloseDevice() with
        // an IORequest that ... failed to open").
        ctx.mem.write_u32(ioreq + IO_DEVICE_OFFSET, 0);
    }
    ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, error as u8);
    ctx.cpu
        .set_data_register(DataRegister(0), error as i32 as u32);
    Ok(())
}

/// `exec.library`'s `CloseDevice` (LVO -450: `A1` = `struct
/// IORequest*`). No return value. Calls the device's `Close` if
/// `io_Device` is a registered device or one loaded from disk
/// ([`crate::execlib::begin_close_device`]), and is a no-op otherwise: real
/// callers close a request whose `OpenDevice` failed (the real `C:/Date`
/// does exactly that on its own failure path). After the device's `Close`,
/// `io_Device` and `io_Unit` are set to -1, as AROS's
/// `rom/exec/closedevice.c` does, so I/O on a closed request fails loudly
/// (see `driver_for`) and a second `CloseDevice` is a no-op.
fn close_device_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    let device = ctx.mem.read_u32(ioreq + IO_DEVICE_OFFSET);
    // A device loaded from disk: its own `Close`, then the request is unbound.
    if let Some(key) = ctx
        .registry
        .loaded_library_by_base(device)
        .filter(|key| key.starts_with(crate::execlib::DEVICE_KEY_PREFIX))
        .map(str::to_string)
    {
        return crate::execlib::begin_close_device(ctx, &key, device, ioreq);
    }
    if let Some(driver) = ctx.devices.by_base(device) {
        (driver.close)(ctx, ioreq)?;
        ctx.mem.write_u32(ioreq + IO_DEVICE_OFFSET, u32::MAX);
        ctx.mem.write_u32(ioreq + IO_UNIT_OFFSET, u32::MAX);
    }
    Ok(())
}

/// `exec.library`'s `DoIO` (LVO -456: `A1` = `struct IORequest*`). `D0`
/// = `io_Error`, sign-extended. Sets `io_Flags` to `IOF_QUICK`, begins
/// the request, and `WaitIO`s unless the device completed it quick (see
/// the module doc). A re-trap after this call blocked in its `WaitIO`
/// finishes that wait instead of sending the request again.
fn do_io_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    const CALL: IoCall = IoCall {
        waits: true,
        ..IoCall::exec(-456, "DoIO")
    };
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    if ctx.timers.is_waiting(ctx.current_task, ioreq) {
        return wait_io(ctx, ioreq, CALL);
    }
    ctx.mem.write_u8(ioreq + IO_FLAGS_OFFSET, IOF_QUICK);
    if begin_io(ctx, ioreq, CALL)? == BeginIo::Blocked {
        return Ok(());
    }
    if ctx.mem.read_u8(ioreq + IO_FLAGS_OFFSET) & IOF_QUICK != 0 {
        let error = ctx.mem.read_u8(ioreq + IO_ERROR_OFFSET) as i8;
        ctx.cpu
            .set_data_register(DataRegister(0), error as i32 as u32);
        return Ok(());
    }
    wait_io(ctx, ioreq, CALL)
}

/// `exec.library`'s `SendIO` (LVO -462: `A1` = `struct IORequest*`). No
/// return value. Sets `io_Flags` to 0 ("The io_Flags field of the
/// IORequest will be set to zero before the request is sent") and begins
/// the request; the device replies it to `mn_ReplyPort`, at once if it
/// completed at once.
fn send_io_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    const CALL: IoCall = IoCall::exec(-462, "SendIO");
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    ctx.mem.write_u8(ioreq + IO_FLAGS_OFFSET, 0);
    begin_io(ctx, ioreq, CALL)?;
    Ok(())
}

/// `exec.library`'s `WaitIO` (LVO -474: `A1` = `struct IORequest*`). `D0`
/// = `io_Error`, sign-extended.
fn wait_io_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    wait_io(ctx, ioreq, IoCall::exec(-474, "WaitIO"))
}

/// `WaitIO`'s body, also `DoIO`'s second half. A request that is complete
/// (`IOF_QUICK`, or replied) needs no wait; otherwise the device's
/// `wait_io` waits for its reply. Then the reply comes off the port
/// (`Remove`, only if it is actually on the port's list, so a `WaitIO`
/// after the program's own `GetMsg` of the reply is harmless here, where
/// real exec would `Remove` a node that is no longer linked), and, if
/// this call slept, the port's signal bit is consumed as real `Wait`
/// consumes it. A reply that was already there leaves the bit as it
/// found it ("the signal bit related the port may remain set. Expect
/// this.", `exec.doc` `WaitIO`).
fn wait_io<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    // Already recorded as waiting: finishing a wait an earlier trap of
    // this call started (woken by the reply, a deadline or an AbortIO).
    let retrap = ctx.timers.is_waiting(task, ioreq);
    let mut waited = retrap;
    ctx.timers.fire_due(ctx.mem, ctx.tasks);
    if !is_complete(ctx.mem, ioreq) {
        let driver = driver_for(ctx, ioreq, call)?;
        ctx.timers.set_waiter(task, ioreq);
        match (driver.wait_io)(ctx, ioreq, call)? {
            WaitStep::Blocked => return Ok(()),
            WaitStep::Done { waited: slept } => waited |= slept,
        }
    }
    ctx.timers.clear_waiter(task);
    // A driver that slept with `Delay`'s machinery (timer.device's) leaves
    // the deadline memo behind when the request completed first. Only on
    // the re-trap of a WaitIO that blocked: then the memo is this wait's,
    // never a Delay that a software interrupt running this WaitIO
    // interrupted.
    if retrap {
        ctx.timers.remove_delay(task);
    }
    let reply_port = ctx.mem.read_u32(ioreq + MN_REPLYPORT);
    if waited
        && let Some((owner, bit)) = crate::execlist::port_signal_target(ctx.mem, reply_port)
        && owner == task
    {
        let recvd = ctx.mem.read_u32(task + TC_SIGRECVD) & !(1u32 << bit);
        ctx.mem.write_u32(task + TC_SIGRECVD, recvd);
    }
    take_reply_off_port(ctx.mem, ioreq);
    let error = ctx.mem.read_u8(ioreq + IO_ERROR_OFFSET) as i8;
    ctx.cpu
        .set_data_register(DataRegister(0), error as i32 as u32);
    Ok(())
}

/// Real `WaitIO`'s wait, for a device whose kept requests are completed
/// by something else (another task's call, an `AbortIO`): `while
/// (ln_Type != NT_REPLYMSG) Wait(1 << mp_SigBit)`. Blocks the task on its
/// reply port's signal; the reply's `PutMsg` signals the port and wakes
/// it, and the re-trapped `WaitIO` looks again. With no other task able
/// to run, a pending timer is the only thing left that could make
/// progress, so the earliest one is fired (as `WaitPort` does); with none,
/// it is a deadlock and fails loudly, as does a port that could never be
/// signalled.
pub(crate) fn wait_for_reply<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<WaitStep, DispatchError> {
    let task = ctx.current_task;
    let port = ctx.mem.read_u32(ioreq + MN_REPLYPORT);
    loop {
        if ctx.mem.read_u8(ioreq + LN_TYPE) == NT_REPLYMSG {
            ctx.mem.write_u32(task + TC_SIGWAIT, 0);
            return Ok(WaitStep::Done { waited: false });
        }
        let target = (port != 0)
            .then(|| crate::execlist::port_signal_target(ctx.mem, port))
            .flatten();
        let Some((_, bit)) = target.filter(|&(owner, _)| owner == task) else {
            ctx.timers.clear_waiter(task);
            return Err(call.fail(format!(
                "request {ioreq:#010x} is still in progress and its reply port {port:#010x} \
                 has no signal bit of this task's to wait on, so nothing could ever wake it"
            )));
        };
        let mask = 1u32 << bit;
        let recvd = ctx.mem.read_u32(task + TC_SIGRECVD);
        if recvd & mask != 0 {
            // `Wait` returns at once on a bit already set, consuming it.
            ctx.mem.write_u32(task + TC_SIGRECVD, recvd & !mask);
            continue;
        }
        if crate::execint::retry_after_softints(ctx)? {
            return Ok(WaitStep::Blocked);
        }
        ctx.mem.write_u32(task + TC_SIGWAIT, mask);
        if ctx
            .tasks
            .block_current_on_signal(ctx.cpu, ctx.mem, ctx.trap_pc, mask)
            .is_ok()
        {
            return Ok(WaitStep::Blocked);
        }
        if !ctx.timers.fire_earliest(ctx.mem, ctx.tasks) {
            ctx.mem.write_u32(task + TC_SIGWAIT, 0);
            ctx.timers.clear_waiter(task);
            return Err(call.fail(format!(
                "waiting for request {ioreq:#010x} would deadlock: it is still in progress, no \
                 other task is runnable and no timer request is pending"
            )));
        }
    }
}

/// Unlinks `ioreq` from its reply port's message list if it is on it. A
/// request that never reached a port (`ln_Type` not `NT_REPLYMSG`) is
/// left alone without a scan, and the scan is capped so a corrupt list
/// of the guest's can't hang the host.
fn take_reply_off_port<M: AddressSpace>(mem: &mut M, ioreq: u32) {
    const MAX_SCAN: u32 = 1 << 16;
    let reply_port = mem.read_u32(ioreq + MN_REPLYPORT);
    if reply_port == 0 || mem.read_u8(ioreq + LN_TYPE) != NT_REPLYMSG {
        return;
    }
    let mut node = mem.read_u32(reply_port + crate::execlist::MP_MSGLIST);
    // The list ends at its tail marker, whose own `ln_Succ` is NULL.
    for _ in 0..MAX_SCAN {
        if node == 0 || mem.read_u32(node + crate::execlist::LN_SUCC) == 0 {
            return;
        }
        if node == ioreq {
            crate::execlist::remove_impl(mem, ioreq);
            return;
        }
        node = mem.read_u32(node + crate::execlist::LN_SUCC);
    }
}

/// `exec.library`'s `CheckIO` (LVO -468: `A1` = `struct IORequest*`).
/// `D0` = the request if it is complete -- `IOF_QUICK` still set, or
/// `ln_Type` `NT_REPLYMSG` (see the module doc) -- else 0. Timers already
/// due complete first, as at every other point this runtime notices the
/// passage of time.
fn check_io_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    ctx.timers.fire_due(ctx.mem, ctx.tasks);
    let result = if is_complete(ctx.mem, ioreq) {
        ioreq
    } else {
        0
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `exec.library`'s `AbortIO` (LVO -480: `A1` = `struct IORequest*`).
/// "A thin jump into the device's own AbortIO vector" (devsoak's
/// `removable.c`), so `D0` is whatever the device returns. The device
/// replies an aborted request with `IOERR_ABORTED`; one that already
/// completed is left alone.
fn abort_io_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let ioreq = ctx.cpu.address_register(AddressRegister(1));
    let device = ctx.mem.read_u32(ioreq + IO_DEVICE_OFFSET);
    if loaded_device(ctx, device) {
        // "A thin jump into the device's own AbortIO vector": the device
        // answers in D0 and replies the request itself.
        let caller_a6 = ctx.cpu.address_register(AddressRegister(6));
        ctx.cpu.set_address_register(AddressRegister(6), device);
        ctx.continuations.trampoline(
            ctx.cpu,
            ctx.mem,
            device.wrapping_sub(36),
            move |ctx: &mut HandlerContext<'_, C>| {
                ctx.cpu.set_address_register(AddressRegister(1), ioreq);
                ctx.cpu.set_address_register(AddressRegister(6), caller_a6);
                Ok(())
            },
        );
        return Ok(());
    }
    let driver = driver_for(ctx, ioreq, IoCall::exec(-480, "AbortIO"))?;
    let result = (driver.abort_io)(ctx, ioreq)?;
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// Registers `exec.library`'s device I/O calls. The devices themselves
/// are registered by their own modules through [`register_device`].
pub(crate) fn register_execio_handlers<C: Cpu + 'static>(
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
    reg_exec!("OpenDevice", open_device_handler::<C>);
    reg_exec!("CloseDevice", close_device_handler::<C>);
    reg_exec!("DoIO", do_io_handler::<C>);
    reg_exec!("SendIO", send_io_handler::<C>);
    reg_exec!("WaitIO", wait_io_handler::<C>);
    reg_exec!("CheckIO", check_io_handler::<C>);
    reg_exec!("AbortIO", abort_io_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, RuntimeError, StartConfig};
    use crate::memory::FlatMemory;

    /// A test device's base: inside the loaded program's area, so the
    /// vectors `register_device` plants never meet the heap.
    const HELD_BASE: u32 = TRAP_TABLE_END + 0x400;
    const NAME: u32 = TRAP_TABLE_END + 0x500;
    const IOREQ: u32 = TRAP_TABLE_END + 0x600;
    /// Where a program stores a result to check after the run.
    const RESULT: u32 = TRAP_TABLE_END + 0x700;

    /// `held.device`'s commands: kept until aborted, and completed at once
    /// with `IOF_QUICK` cleared (a device deciding to reply even though
    /// the caller asked for quick I/O), `io_Error` 5. Anything else
    /// completes at once with `io_Error` 0.
    const CMD_HOLD: u16 = 1;
    const CMD_ASYNC_INLINE: u16 = 2;
    const CMD_AT_ONCE: u16 = 3;

    fn held_open(
        ctx: &mut HandlerContext<'_, M68kCpu>,
        ioreq: u32,
        _unit: u32,
        _flags: u32,
    ) -> Result<i8, DispatchError> {
        ctx.mem.write_u32(ioreq + IO_DEVICE_OFFSET, HELD_BASE);
        Ok(0)
    }

    fn held_close(
        _ctx: &mut HandlerContext<'_, M68kCpu>,
        _ioreq: u32,
    ) -> Result<(), DispatchError> {
        Ok(())
    }

    fn held_begin_io(
        ctx: &mut HandlerContext<'_, M68kCpu>,
        ioreq: u32,
        _call: IoCall,
    ) -> Result<BeginIo, DispatchError> {
        match ctx.mem.read_u16(ioreq + IO_COMMAND_OFFSET) {
            CMD_HOLD => Ok(BeginIo::Pending),
            CMD_ASYNC_INLINE => {
                let flags = ctx.mem.read_u8(ioreq + IO_FLAGS_OFFSET);
                ctx.mem
                    .write_u8(ioreq + IO_FLAGS_OFFSET, flags & !IOF_QUICK);
                ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, 5);
                Ok(BeginIo::Done)
            }
            _ => {
                ctx.mem.write_u8(ioreq + IO_ERROR_OFFSET, 0);
                Ok(BeginIo::Done)
            }
        }
    }

    fn held_abort_io(
        ctx: &mut HandlerContext<'_, M68kCpu>,
        ioreq: u32,
    ) -> Result<u32, DispatchError> {
        if !is_complete(ctx.mem, ioreq) {
            ctx.mem
                .write_u8(ioreq + IO_ERROR_OFFSET, IOERR_ABORTED as u8);
            reply_io_request(ctx.mem, ctx.tasks, ioreq);
        }
        Ok(0)
    }

    fn held_driver() -> DeviceDriver<M68kCpu> {
        DeviceDriver {
            name: "held.device",
            base: HELD_BASE,
            open: held_open,
            close: held_close,
            begin_io: held_begin_io,
            abort_io: held_abort_io,
            wait_io: wait_for_reply::<M68kCpu>,
        }
    }

    /// A tiny assembler for the programs below. [`Program::new`] starts
    /// with `A6` = ExecBase, a `CreateMsgPort` in `A2` that becomes
    /// `IOREQ`'s reply port, and `OpenDevice("held.device", 0, IOREQ, 0)`.
    struct Program(Vec<u16>);

    impl Program {
        fn bare() -> Self {
            Self(vec![0x2C78, 0x0004]) // movea.l 4.w,a6
        }

        fn new() -> Self {
            let mut p = Self::bare();
            p.call(-666); // CreateMsgPort
            p.0.push(0x2440); // movea.l d0,a2
            p.a1_ioreq();
            p.0.extend([0x234A, MN_REPLYPORT as u16]); // move.l a2,mn_ReplyPort(a1)
            p.0.extend([0x207C, (NAME >> 16) as u16, NAME as u16]); // movea.l #NAME,a0
            p.0.extend([0x7000, 0x7200]); // moveq #0,d0; moveq #0,d1
            p.call(-444); // OpenDevice
            p
        }

        fn a1_ioreq(&mut self) {
            self.0.extend([0x227C, (IOREQ >> 16) as u16, IOREQ as u16]);
        }

        fn call(&mut self, lvo: i32) {
            self.0.extend([0x4EAE, lvo as i16 as u16]);
        }

        /// `IOREQ`'s `io_Command` = `command`, then `lvo` on it.
        fn io(&mut self, command: u16, lvo: i32) {
            self.a1_ioreq();
            // move.w #command,io_Command(a1)
            self.0.extend([0x337C, command, IO_COMMAND_OFFSET as u16]);
            self.call(lvo);
        }

        /// `lvo` on `IOREQ` as it is.
        fn again(&mut self, lvo: i32) {
            self.a1_ioreq();
            self.call(lvo);
        }

        /// `move.l d0,RESULT + offset`.
        fn store_d0(&mut self, offset: u32) {
            let addr = RESULT + offset;
            self.0.extend([0x23C0, (addr >> 16) as u16, addr as u16]);
        }

        /// Ends the program (exit code = `D0`) and runs it.
        fn run(mut self) -> (Result<i32, RuntimeError>, Runtime<M68kCpu>) {
            self.0.push(0x4E75); // rts
            let mut mem = FlatMemory::new(0x2_0000);
            let entry = TRAP_TABLE_END;
            for (i, &w) in self.0.iter().enumerate() {
                mem.write_u16(entry + 2 * i as u32, w);
            }
            crate::guestmem::write_c_string(&mut mem, NAME, b"held.device");
            let mut rt = Runtime::new(
                M68kCpu::new(),
                mem,
                StartConfig {
                    entry,
                    load_end: entry + 0x800,
                    ..StartConfig::default()
                },
            );
            rt.register_device_for_test(held_driver());
            let result = rt.run(&mut Vec::new(), None);
            (result, rt)
        }
    }

    fn port_of(rt: &Runtime<M68kCpu>) -> u32 {
        rt.memory().read_u32(IOREQ + MN_REPLYPORT)
    }

    fn port_head(rt: &Runtime<M68kCpu>) -> Option<u32> {
        let list = port_of(rt) + crate::execlist::MP_MSGLIST;
        let head = rt.memory().read_u32(list + crate::execlist::LH_HEAD);
        (head != list + 4).then_some(head)
    }

    fn loud_failure(result: Result<i32, RuntimeError>, handler: &str) -> String {
        match result {
            Err(RuntimeError::Dispatch(DispatchError::HandlerFailed {
                handler_name,
                message,
                ..
            })) if handler_name == handler => message,
            other => panic!("expected a loud {handler} failure, got {other:?}"),
        }
    }

    #[test]
    fn a_kept_request_is_in_progress_until_abort_io_replies_it_and_wait_io_takes_it() {
        let mut p = Program::new();
        p.io(CMD_HOLD, -462); // SendIO
        p.again(-468); // CheckIO
        p.store_d0(0);
        p.again(-480); // AbortIO
        p.again(-468); // CheckIO
        p.store_d0(4);
        p.again(-474); // WaitIO
        let (result, rt) = p.run();
        assert_eq!(
            result.unwrap(),
            i32::from(IOERR_ABORTED),
            "WaitIO returns io_Error"
        );
        assert_eq!(
            rt.memory().read_u32(RESULT),
            0,
            "CheckIO: still in progress"
        );
        assert_eq!(
            rt.memory().read_u32(RESULT + 4),
            IOREQ,
            "CheckIO: replied, so done"
        );
        assert_eq!(port_head(&rt), None, "WaitIO took the reply off the port");
    }

    #[test]
    fn abort_io_of_a_completed_request_leaves_it_alone() {
        let mut p = Program::new();
        p.io(CMD_AT_ONCE, -462); // SendIO: replied at once
        p.again(-480); // AbortIO
        let (result, rt) = p.run();
        result.unwrap();
        assert_eq!(rt.memory().read_u8(IOREQ + IO_ERROR_OFFSET), 0);
        assert_eq!(port_head(&rt), Some(IOREQ));
        assert_eq!(
            rt.memory().read_u32(IOREQ + crate::execlist::LN_SUCC),
            port_of(&rt) + crate::execlist::MP_MSGLIST + 4,
            "replied once: the request is the port's only message"
        );
    }

    #[test]
    fn wait_io_on_a_request_nothing_can_complete_fails_loudly_instead_of_hanging() {
        let mut p = Program::new();
        p.io(CMD_HOLD, -462); // SendIO
        p.again(-474); // WaitIO: no other task, no timer
        let message = loud_failure(p.run().0, "WaitIO");
        assert!(message.contains("deadlock"), "{message}");
    }

    #[test]
    fn send_io_of_a_request_completed_at_once_is_replied_to_its_port() {
        let mut p = Program::new();
        p.io(CMD_AT_ONCE, -462); // SendIO
        let (result, rt) = p.run();
        result.unwrap();
        assert_eq!(port_head(&rt), Some(IOREQ));
        assert_eq!(rt.memory().read_u8(IOREQ + LN_TYPE), NT_REPLYMSG);
        let main = rt.current_task();
        let bit = rt
            .memory()
            .read_u8(port_of(&rt) + crate::execlist::MP_SIGBIT);
        assert_ne!(
            rt.memory().read_u32(main + TC_SIGRECVD) & (1 << bit),
            0,
            "the reply signals the port's task"
        );
    }

    #[test]
    fn do_io_completed_quick_posts_no_message() {
        let mut p = Program::new();
        p.io(CMD_AT_ONCE, -456); // DoIO
        let (result, rt) = p.run();
        assert_eq!(result.unwrap(), 0);
        assert_eq!(port_head(&rt), None);
        assert_eq!(
            rt.memory().read_u8(IOREQ + IO_FLAGS_OFFSET) & IOF_QUICK,
            IOF_QUICK
        );
    }

    #[test]
    fn do_io_waits_for_and_removes_the_reply_when_the_device_clears_iof_quick() {
        let mut p = Program::new();
        p.io(CMD_ASYNC_INLINE, -456); // DoIO
        let (result, rt) = p.run();
        assert_eq!(
            result.unwrap(),
            5,
            "DoIO returns the replied request's io_Error"
        );
        assert_eq!(port_head(&rt), None, "DoIO's WaitIO took the reply off");
    }

    #[test]
    fn begin_io_vector_leaves_io_flags_as_the_caller_set_them() {
        // amiga.lib BeginIO with io_Flags 0 on a command finished at once:
        // replied, like SendIO, but through the device's own -30 vector.
        let mut p = Program::new();
        p.a1_ioreq();
        p.0.extend([0x137C, 0, IO_FLAGS_OFFSET as u16]); // move.b #0,io_Flags(a1)
        p.0.extend([0x337C, CMD_AT_ONCE, IO_COMMAND_OFFSET as u16]);
        p.0.extend([0x2C69, IO_DEVICE_OFFSET as u16]); // movea.l io_Device(a1),a6
        p.call(LVO_BEGINIO);
        p.store_d0(0);
        // ...and with IOF_QUICK: completed inline, no second message.
        p.a1_ioreq();
        p.0.extend([0x137C, IOF_QUICK as u16, IO_FLAGS_OFFSET as u16]);
        p.call(LVO_BEGINIO);
        let (result, rt) = p.run();
        result.unwrap();
        assert_eq!(
            port_head(&rt),
            Some(IOREQ),
            "the io_Flags 0 send was replied"
        );
        assert_eq!(
            rt.memory().read_u32(IOREQ + crate::execlist::LN_SUCC),
            port_of(&rt) + crate::execlist::MP_MSGLIST + 4,
            "the IOF_QUICK send posted nothing more"
        );
        assert_eq!(
            rt.memory().read_u8(IOREQ + IO_FLAGS_OFFSET),
            IOF_QUICK,
            "BeginIO leaves io_Flags as the caller set them"
        );
    }

    #[test]
    fn do_io_on_a_request_that_never_opened_fails_loudly() {
        let mut p = Program::new();
        p.a1_ioreq();
        p.0.extend([0x42A9, IO_DEVICE_OFFSET as u16]); // clr.l io_Device(a1)
        p.call(-456); // DoIO
        let message = loud_failure(p.run().0, "DoIO");
        assert!(message.contains("not an open device"), "{message}");
    }

    #[test]
    fn open_device_of_an_unknown_name_fails_with_ioerr_openfail() {
        let mut p = Program::bare();
        // "eld.device": the test device's name, one byte in.
        p.0.extend([0x207C, ((NAME + 1) >> 16) as u16, (NAME + 1) as u16]);
        p.a1_ioreq();
        p.0.extend([0x7000, 0x7200]);
        p.call(-444); // OpenDevice
        let (result, rt) = p.run();
        assert_eq!(result.unwrap(), i32::from(IOERR_OPENFAIL));
        assert_eq!(
            rt.memory().read_u8(IOREQ + IO_ERROR_OFFSET) as i8,
            IOERR_OPENFAIL
        );
    }

    #[test]
    fn an_opened_but_never_sent_request_is_done_for_check_io() {
        // CreateIORequest-style NT_MESSAGE, then OpenDevice (Program::new):
        // the common "if (CheckIO(tr)) { set up; SendIO(tr); }" kick-off.
        let mut p = Program::new();
        p.again(-468); // CheckIO
        let (result, rt) = p.run();
        assert_eq!(result.unwrap() as u32, IOREQ);
        assert_eq!(rt.memory().read_u8(IOREQ + LN_TYPE), NT_REPLYMSG);
    }

    #[test]
    fn close_device_trashes_io_device_so_later_io_fails_loudly() {
        let mut p = Program::new();
        p.again(-450); // CloseDevice
        p.again(-450); // CloseDevice again: a no-op
        p.io(CMD_AT_ONCE, -462); // SendIO on the closed request
        let (result, rt) = p.run();
        let message = loud_failure(result, "SendIO");
        assert!(message.contains("not an open device"), "{message}");
        assert_eq!(rt.memory().read_u32(IOREQ + IO_DEVICE_OFFSET), u32::MAX);
        assert_eq!(rt.memory().read_u32(IOREQ + IO_UNIT_OFFSET), u32::MAX);
    }

    #[test]
    fn a_failed_open_leaves_no_device_in_the_request() {
        let mut p = Program::bare();
        p.a1_ioreq();
        // move.l #HELD_BASE,io_Device(a1): left over from an earlier open.
        p.0.extend([
            0x237C,
            (HELD_BASE >> 16) as u16,
            HELD_BASE as u16,
            IO_DEVICE_OFFSET as u16,
        ]);
        p.0.extend([0x207C, ((NAME + 1) >> 16) as u16, (NAME + 1) as u16]);
        p.0.extend([0x7000, 0x7200]);
        p.call(-444); // OpenDevice("eld.device"): fails
        let (result, rt) = p.run();
        assert_eq!(result.unwrap(), i32::from(IOERR_OPENFAIL));
        assert_eq!(rt.memory().read_u32(IOREQ + IO_DEVICE_OFFSET), 0);
    }

    #[test]
    fn expunge_and_extfunc_vectors_return_zero() {
        let mut p = Program::bare();
        // movea.l #HELD_BASE,a6
        p.0.extend([0x2C7C, (HELD_BASE >> 16) as u16, HELD_BASE as u16]);
        p.0.push(0x70FF); // moveq #-1,d0
        p.call(LVO_EXPUNGE);
        p.store_d0(0);
        p.0.push(0x70FF);
        p.call(LVO_EXTFUNC);
        let (result, rt) = p.run();
        assert_eq!(result.unwrap(), 0);
        assert_eq!(rt.memory().read_u32(RESULT), 0);
    }
}
