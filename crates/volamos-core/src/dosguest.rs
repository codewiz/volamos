//! Packet I/O on a `FileHandle` that a guest program is the handler for
//! (issue #611).
//!
//! A program can make a `FileHandle` of its own and set its `fh_Type` to a
//! `MsgPort` it serves, `fh_Arg1` to whatever names the stream to it: a
//! DOS handler, for that handle. `bebbosshd` does so for the streams of
//! the command it runs for an SSH client (`SYS_Input`/`SYS_Output` of
//! `SystemTagList()`, copies of its own `Input()` handle with `fh_Type`
//! the server's port) and answers the command's `ACTION_READ`,
//! `ACTION_WRITE`, `ACTION_WAIT_CHAR`, `ACTION_SCREEN_MODE` and `ACTION_END`
//! itself with `ReplyPkt()`. Real `dos.library` sends those packets for
//! `Read()`, `Write()`, `WaitForChar()`, `SetMode()` and `Close()` on any
//! handle; this runtime serves the handles it made itself on the host and
//! had no way to talk to a handler of the guest's own.
//!
//! # What this does
//!
//! A handle is the guest's when it is not one this runtime manages
//! ([`crate::dosfile::DosState::handles`]), is mapped, and its `fh_Type` is a
//! `MsgPort` that is not the host filesystem port: then the call builds the
//! packet (`dp_Arg1` = `fh_Arg1`, and for a transfer `dp_Arg2` = a buffer,
//! `dp_Arg3` = the length), `PutMsg()`s it to that port and blocks the task
//! until the reply arrives, as `DoPkt()` does. `dp_Res1` is the result and
//! `dp_Res2` the `IoErr()`.
//!
//! The reply comes to the calling process's own `pr_MsgPort`, named in
//! `dp_Port` and in the message's `mn_ReplyPort` as `DoPkt()` names it: a
//! handler that tells its clients apart does so by that port (`bebbosshd`
//! finds the stream of a `WaitForChar()` by it, `ACTION_WAIT_CHAR` having
//! no other argument that names one), and may answer with `ReplyPkt()` or
//! its own `PutMsg()`. The caller is not woken by a signal but through the
//! scheduler ([`crate::taskswitch::TaskScheduler::watch_reply_port`], which
//! [`crate::execlist::signal_port_task`] consults) the way a task waits on a
//! `PIPE:`: it is parked ([`crate::dospipe::park_on_pipe`]) and the call is
//! entered again from the start when the reply is in, so the state kept
//! between the two is [`GuestIo`]'s record of the request.
//!
//! The handler being the caller's own task, or no other task being able to
//! run, is a deadlock, reported as one, as for a pipe.
//!
//! # Limits
//!
//! - `Seek`, `Flush` and the rest are not sent: a guest handler's reads and
//!   writes are packet-for-call, with no buffering of the stream's own (the
//!   buffered calls, `FGetC` and `FPuts` among them, go through `Read`/`Write`
//!   one at a time).
//! - `Close()` sends `ACTION_END` and does not free the handle: the guest made
//!   it.

use crate::cpu::Cpu;
use crate::dispatch::{DispatchError, HandlerContext};
use crate::dosfile::DosState;
use crate::dospipe::{Outcome, Parked, park_on};
use crate::execlist::{LN_NAME, LN_TYPE, MSGPORT_SIZE, NT_MESSAGE, NT_MSGPORT};
use crate::memory::AddressSpace;
use std::collections::BTreeMap;

/// `ACTION_READ`, `ACTION_WRITE`, `ACTION_END`, `ACTION_WAIT_CHAR` and
/// `ACTION_SCREEN_MODE` (`<dos/dosextens.h>`).
pub(crate) const ACTION_READ: u32 = 82;
pub(crate) const ACTION_WRITE: u32 = 87;
pub(crate) const ACTION_END: u32 = 1007;
pub(crate) const ACTION_WAIT_CHAR: u32 = 20;
pub(crate) const ACTION_SCREEN_MODE: u32 = 994;

/// `struct DosPacket` field offsets (all `LONG`s) and size, and the
/// `struct Message` in front of it ([`PACKET_BLOCK_SIZE`]).
const DP_LINK: u32 = 0;
const DP_PORT: u32 = 4;
const DP_TYPE: u32 = 8;
const DP_RES1: u32 = 12;
const DP_RES2: u32 = 16;
const DP_ARG1: u32 = 20;
const DP_ARG2: u32 = 24;
const DP_ARG3: u32 = 28;
/// `sizeof(struct Message)`: a `Node` (14), `mn_ReplyPort` (4), `mn_Length` (2).
const MESSAGE_SIZE: u32 = 20;
const MN_REPLYPORT: u32 = 14;
const MN_LENGTH: u32 = 18;
/// `sizeof(struct DosPacket)`: `dp_Link`..`dp_Arg7`.
const PACKET_SIZE: u32 = 48;
/// One heap block: the message, then the packet.
const PACKET_BLOCK_SIZE: u32 = MESSAGE_SIZE + PACKET_SIZE;
/// `FileHandle.fh_Arg1`'s offset (`<dos/dosextens.h>`): what the packet's
/// `dp_Arg1` is for an I/O action.
const FH_ARG1: u32 = 36;
const FH_TYPE: u32 = 8;
/// `sizeof(struct FileHandle)`.
const FILE_HANDLE_SIZE: u32 = 44;

/// What the task being waited for is blocked on, and what it will need to
/// finish the call when the reply is in.
#[derive(Debug, Clone, Copy)]
struct Request {
    /// The heap block holding the message and the packet.
    block: u32,
    /// The data buffer handed to the handler (`dp_Arg2`), or 0.
    buffer: u32,
    /// The reply port named in the packet: the process's `pr_MsgPort`.
    reply_port: u32,
    /// What the parked task waits on ([`crate::dospipe::park_on_pipe`]).
    wait_id: u32,
    /// The bytes asked for ([`Transfer::Read`]), to bound the copy back.
    len: u32,
}

/// The guest-handler I/O state of a [`DosState`]: each task's request in
/// flight.
#[derive(Debug, Default)]
pub struct GuestIo {
    requests: BTreeMap<u32, Request>,
}

/// What a call hands the handler.
pub(crate) enum Transfer<'a> {
    /// No buffer: `dp_Arg2` and `dp_Arg3` are as given.
    None,
    /// A buffer of this many bytes for the handler to fill; what it put
    /// there comes back in [`Reply::data`].
    Read(u32),
    /// A buffer holding these bytes for the handler to take.
    Write(&'a [u8]),
}

/// The handler's answer to a request.
pub(crate) struct Reply {
    pub res1: u32,
    pub res2: u32,
    /// What a [`Transfer::Read`] buffer held after the reply, up to
    /// `dp_Res1` bytes.
    pub data: Vec<u8>,
}

/// The port of the guest handler behind the handle at `addr` for the calling
/// task, if it has one ([`DosState::guest_handler_port`]); none for a task
/// that is not a process, which has no `pr_MsgPort` to be answered at.
pub(crate) fn handler_port<C: Cpu>(ctx: &HandlerContext<'_, C>, addr: u32) -> Option<u32> {
    if ctx.mem.read_u8(ctx.current_task + LN_TYPE) != crate::exectask::NT_PROCESS {
        return None;
    }
    ctx.dos.guest_handler_port(&*ctx.mem, addr)
}

impl GuestIo {
    /// Forgets the request of `task`, which has ended with it in flight. The
    /// packet and buffer are left allocated: the handler still holds them and
    /// may yet write there.
    pub(crate) fn abandon(&mut self, tasks: &mut crate::taskswitch::TaskScheduler, task: u32) {
        if let Some(request) = self.requests.remove(&task) {
            tasks.unwatch_reply_port(request.reply_port);
        }
    }
}

impl DosState {
    /// The port of the guest handler behind the `FileHandle` at `addr`, if it
    /// has one: a handle this runtime does not manage, whose `fh_Type` is a
    /// `MsgPort` that is not one of the host-serviced ones.
    pub(crate) fn guest_handler_port(&self, mem: &dyn AddressSpace, addr: u32) -> Option<u32> {
        if addr == 0 || self.handles.contains_key(&addr) || !mem.is_mapped(addr, FILE_HANDLE_SIZE) {
            return None;
        }
        let port = mem.read_u32(addr.wrapping_add(FH_TYPE));
        if port == 0
            || self.is_host_handler_port(port)
            || crate::dosdevlist::volume_for_task_id(self, port).is_some()
            || !mem.is_mapped(port, MSGPORT_SIZE)
            || mem.read_u8(port.wrapping_add(LN_TYPE)) != NT_MSGPORT
        {
            return None;
        }
        Some(port)
    }
}

/// Sends `action` with `args` (`dp_Arg1`..) to the handler at `port` for
/// the handle at `addr` and waits for its reply, blocking the task and
/// returning [`Outcome::Switched`] until it comes: the call is entered
/// again, with the request in flight, then. `lvo`/`what` name the call in a
/// deadlock error.
#[allow(clippy::too_many_arguments)]
pub(crate) fn transact<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    port: u32,
    action: u32,
    arg1: Option<u32>,
    transfer: Transfer<'_>,
    lvo: i32,
    what: &str,
) -> Result<Outcome<Reply>, DispatchError> {
    let task = ctx.current_task;
    let request = match ctx.dos.guest_io.requests.get(&task).copied() {
        Some(request) => request,
        None => match start(ctx, addr, port, action, arg1, &transfer, task) {
            Ok(request) => request,
            Err(code) => return Ok(Outcome::Done(Err(code))),
        },
    };
    loop {
        if crate::execlist::take_msg_impl(ctx.mem, request.reply_port, request.block) {
            let reply = finish(ctx, request, task, &transfer);
            return Ok(Outcome::Done(Ok(reply)));
        }
        ctx.tasks
            .watch_reply_port(request.reply_port, request.wait_id);
        let reason = "on a handle the program is the handler for would deadlock: the handler \
                      has not answered, no other task is runnable and no pending timer \
                      could ever change that (the handler cannot be the task that asked)";
        match park_on(ctx, request.wait_id, lvo, what, reason)? {
            Parked::Switched => return Ok(Outcome::Switched),
            Parked::Retry => {}
        }
    }
}

/// Builds the packet, queues it on the handler's port and records it.
fn start<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    port: u32,
    action: u32,
    arg1: Option<u32>,
    transfer: &Transfer<'_>,
    task: u32,
) -> Result<Request, i32> {
    let reply_port = task + crate::exectask::PR_MSGPORT_OFFSET;
    let (buffer, len) = match transfer {
        Transfer::None => (0, 0),
        Transfer::Read(len) => (alloc(ctx, *len)?, *len),
        Transfer::Write(data) => {
            let buffer = alloc(ctx, data.len() as u32)?;
            for (i, &b) in data.iter().enumerate() {
                ctx.mem.write_u8(buffer.wrapping_add(i as u32), b);
            }
            (buffer, data.len() as u32)
        }
    };
    let block = match ctx.heap.alloc(&mut *ctx.mem, PACKET_BLOCK_SIZE) {
        Ok(block) => block,
        Err(_) => {
            if buffer != 0 {
                let _ = ctx.heap.free(buffer);
            }
            return Err(crate::dosfile::ERROR_NO_FREE_STORE);
        }
    };
    for i in 0..PACKET_BLOCK_SIZE {
        ctx.mem.write_u8(block + i, 0);
    }
    let (msg, pkt) = (block, block + MESSAGE_SIZE);
    ctx.mem.write_u8(msg + LN_TYPE, NT_MESSAGE);
    ctx.mem.write_u32(msg + LN_NAME, pkt);
    ctx.mem.write_u32(msg + MN_REPLYPORT, reply_port);
    ctx.mem.write_u16(msg + MN_LENGTH, PACKET_SIZE as u16);
    ctx.mem.write_u32(pkt + DP_LINK, msg);
    ctx.mem.write_u32(pkt + DP_PORT, reply_port);
    ctx.mem.write_u32(pkt + DP_TYPE, action);
    // The handler knows the stream by `fh_Arg1`.
    let fh_arg1 = arg1.unwrap_or_else(|| ctx.mem.read_u32(addr.wrapping_add(FH_ARG1)));
    ctx.mem.write_u32(pkt + DP_ARG1, fh_arg1);
    ctx.mem.write_u32(pkt + DP_ARG2, buffer);
    ctx.mem.write_u32(pkt + DP_ARG3, len);
    crate::execlist::put_msg_impl(ctx.mem, port, msg, NT_MESSAGE);
    crate::execlist::signal_port_task(ctx.mem, ctx.tasks, port);
    let wait_id = ctx.dos.next_pipe_id;
    ctx.dos.next_pipe_id += 1;
    let request = Request {
        block,
        buffer,
        reply_port,
        wait_id,
        len,
    };
    ctx.dos.guest_io.requests.insert(task, request);
    Ok(request)
}

/// A heap block of `len` bytes (at least 4, so a zero-length transfer still
/// has an address to give).
fn alloc<C: Cpu>(ctx: &mut HandlerContext<'_, C>, len: u32) -> Result<u32, i32> {
    ctx.heap
        .alloc(&mut *ctx.mem, len.max(4))
        .map_err(|_| crate::dosfile::ERROR_NO_FREE_STORE)
}

/// Reads the answer out of the replied packet and frees what the request
/// took.
fn finish<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    request: Request,
    task: u32,
    transfer: &Transfer<'_>,
) -> Reply {
    let pkt = request.block + MESSAGE_SIZE;
    let res1 = ctx.mem.read_u32(pkt + DP_RES1);
    let res2 = ctx.mem.read_u32(pkt + DP_RES2);
    let mut data = Vec::new();
    if matches!(transfer, Transfer::Read(_)) && (res1 as i32) > 0 {
        let n = res1.min(request.len);
        data = (0..n)
            .map(|i| ctx.mem.read_u8(request.buffer.wrapping_add(i)))
            .collect();
    }
    ctx.tasks.unwatch_reply_port(request.reply_port);
    ctx.dos.guest_io.requests.remove(&task);
    if request.buffer != 0 {
        let _ = ctx.heap.free(request.buffer);
    }
    let _ = ctx.heap.free(request.block);
    Reply { res1, res2, data }
}

/// `Read` on a guest handler's handle: `ACTION_READ`, up to `len` bytes.
pub(crate) fn read<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    port: u32,
    len: usize,
    lvo: i32,
    what: &str,
) -> Result<Outcome<Vec<u8>>, DispatchError> {
    let outcome = transact(
        ctx,
        addr,
        port,
        ACTION_READ,
        None,
        Transfer::Read(len as u32),
        lvo,
        what,
    )?;
    Ok(match outcome {
        Outcome::Switched => Outcome::Switched,
        Outcome::Done(Err(code)) => Outcome::Done(Err(code)),
        Outcome::Done(Ok(reply)) if (reply.res1 as i32) < 0 => {
            Outcome::Done(Err(reply.res2 as i32))
        }
        Outcome::Done(Ok(reply)) => Outcome::Done(Ok(reply.data)),
    })
}

/// `Write` on a guest handler's handle: `ACTION_WRITE`; the bytes it took.
pub(crate) fn write<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    port: u32,
    data: &[u8],
    lvo: i32,
    what: &str,
) -> Result<Outcome<usize>, DispatchError> {
    let outcome = transact(
        ctx,
        addr,
        port,
        ACTION_WRITE,
        None,
        Transfer::Write(data),
        lvo,
        what,
    )?;
    Ok(match outcome {
        Outcome::Switched => Outcome::Switched,
        Outcome::Done(Err(code)) => Outcome::Done(Err(code)),
        Outcome::Done(Ok(reply)) if (reply.res1 as i32) < 0 => {
            Outcome::Done(Err(reply.res2 as i32))
        }
        Outcome::Done(Ok(reply)) => Outcome::Done(Ok(reply.res1 as usize)),
    })
}

/// A packet with no data buffer (`ACTION_END`, `ACTION_WAIT_CHAR`,
/// `ACTION_SCREEN_MODE`): `(dp_Res1, dp_Res2)`, `dp_Arg1` replacing
/// `fh_Arg1` where the action takes something else first.
pub(crate) fn simple<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    port: u32,
    action: u32,
    arg1: Option<u32>,
    lvo: i32,
    what: &str,
) -> Result<Outcome<(u32, u32)>, DispatchError> {
    let outcome = transact(ctx, addr, port, action, arg1, Transfer::None, lvo, what)?;
    Ok(match outcome {
        Outcome::Switched => Outcome::Switched,
        Outcome::Done(Err(code)) => Outcome::Done(Err(code)),
        Outcome::Done(Ok(reply)) => Outcome::Done(Ok((reply.res1, reply.res2))),
    })
}

/// A call the handler answers yes or no (`Close`, `SetMode`, `WaitForChar`):
/// sends `action`, then sets `IoErr()` from `dp_Res2` and `D0` to `DOSTRUE`
/// or `DOSFALSE` from `dp_Res1`. With the task parked, returns at once; the
/// call is entered again when the reply is in.
pub(crate) fn bool_call<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    addr: u32,
    port: u32,
    action: u32,
    arg1: Option<u32>,
    name: &str,
) -> Result<(), DispatchError> {
    let lvo = crate::dospipe::dos_lvo(name);
    let (res1, res2) = match simple(ctx, addr, port, action, arg1, lvo, name)? {
        Outcome::Switched => return Ok(()),
        Outcome::Done(Ok(pair)) => pair,
        Outcome::Done(Err(code)) => (0, code as u32),
    };
    ctx.dos.set_io_err(res2 as i32);
    let result = if res1 != 0 {
        crate::dosfile::DOSTRUE
    } else {
        crate::dosfile::DOSFALSE
    };
    ctx.cpu
        .set_data_register(crate::cpu::DataRegister(0), result);
    Ok(())
}
