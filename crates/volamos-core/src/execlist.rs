//! `exec.library` list/node primitives and single-threaded message ports
//! (Phase 3 stage 4).
//!
//! Per `docs/plan.md`'s Phase 3 scope, this module implements list/node
//! and message-port primitives "to the degree single-threaded CLI tools
//! touch them" -- i.e. faithfully enough that a guest program which
//! itself walks or builds these structures directly (rather than going
//! exclusively through the LVOs below) sees exactly the same bytes a real
//! AmigaOS kernel would have left there, but with no actual task
//! scheduling, signalling, or cross-process delivery behind it (there is
//! only ever one guest "task" running).
//!
//! # `struct Node` / `struct List` layout
//!
//! ```text
//! struct Node {              struct List {
//!     APTR  ln_Succ;   +0        struct Node *lh_Head;      +0
//!     APTR  ln_Pred;   +4        struct Node *lh_Tail;      +4
//!     UBYTE ln_Type;   +8        struct Node *lh_TailPred;  +8
//!     BYTE  ln_Pri;    +9        UBYTE        lh_Type;      +12
//!     char *ln_Name;   +10       UBYTE        lh_pad;       +13
//! };                  (14)   };                            (14)
//! ```
//!
//! Both structs are deliberately the same size (14 bytes) with the same
//! first two 4-byte fields -- this is not a coincidence, it's the classic
//! Exec "sentinel" trick every real list-manipulation routine below
//! depends on: a `struct List` can be treated as *two overlapping fake
//! `Node`s* sharing memory with it (one representing "the node before the
//! head", one "the node after the tail"), which is what lets `AddHead`/
//! `AddTail`/`Remove`/`RemHead`/`RemTail`/`Insert` avoid ever
//! special-casing an empty list. [`init_list_header`] sets this up exactly
//! as the real `NewList()` macro does:
//!
//! ```text
//! lh_Head     = &lh_Tail        (a fake Node whose ln_Succ is 0)
//! lh_Tail     = NULL
//! lh_TailPred = &lh_Head        (a fake Node whose ln_Pred is 0)
//! ```
//!
//! With that in place, walking `node = node->ln_Succ` from `lh_Head`
//! naturally terminates when `node` becomes the address `&lh_Tail`
//! itself, whose own `ln_Succ` field *is* `lh_Tail`, which is `0` --  no
//! `if (node == NULL)` check ever needed, exactly matching real Exec
//! semantics (and real Exec's actual C source, ported here as literally
//! as the register-based calling convention allows). Every function below
//! is transcribed from the well-known `exec/lists.c` algorithms (these
//! are, like the LVO offset facts documented in `docs/plan.md`'s fd/SFD
//! section, bare non-copyrightable algorithmic facts -- there is exactly
//! one way to implement a doubly-linked list with O(1) head/tail
//! operations and no NULL-check branches), not reverse-engineered or
//! guessed at.
//!
//! [`init_list_header`] is `pub` specifically so future modules (task
//! lists, library lists, ...) can reuse it -- there is no `NewList` LVO
//! (it's an `amiga.lib` macro, not a real library call), so this is the
//! only place that logic needs to live.
//!
//! # Message ports
//!
//! ```text
//! struct MsgPort {                    struct Message {
//!     struct Node mp_Node;    +0..14      struct Node mn_Node;   +0..14
//!     UBYTE   mp_Flags;       +14         struct MsgPort         +14
//!     UBYTE   mp_SigBit;      +15            *mn_ReplyPort;
//!     void   *mp_SigTask;     +16         UWORD mn_Length;       +18
//!     struct List mp_MsgList; +20..34  };                        (20)
//! };                                  (34)
//! ```
//!
//! [`create_msg_port_handler`] allocates a 34-byte `MsgPort` off the guest
//! heap and initializes it like real `CreateMsgPort`: `mp_Flags` =
//! [`PA_SIGNAL`] (`0`), `mp_SigTask` = [`HandlerContext::current_task`],
//! and `mp_SigBit` = a real `AllocSignal(-1)` bit (the highest free one;
//! `NULL` is returned if none is left, and `DeleteMsgPort` frees it).
//! Ports initialised by [`init_msg_port_fields`] alone -- the embedded
//! `pr_MsgPort` of the main process and Intuition's window ports -- carry
//! [`MSGPORT_SIGBIT_PLACEHOLDER`] (`0`) instead, a bit that is never a
//! genuine port bit (bits 0-15 are pre-allocated system bits), meaning
//! "no real signal": nothing ever signals or waits on those. A process
//! made by `CreateNewProc` is the exception: its `pr_MsgPort` gets a real
//! bit (`exectask::give_process_port_a_signal`), since such a process may
//! wait on its own port.
//!
//! [`GetMsg`] (LVO -372) never blocks: it's a plain `RemHead` of
//! `mp_MsgList`, returning `NULL` on an empty port -- real `GetMsg`'s own
//! contract; the *blocking* wait is [`WaitPort`]. [`PutMsg`] and
//! [`ReplyMsg`] queue the message and then [`signal_port_task`] the
//! port's owner with `1 << mp_SigBit`, as real exec does, so a task
//! asleep in `Wait` on the port's bit is woken by another task's message
//! (issue #359; before `CreateNewProc` there was nobody to wake). A port
//! made by [`create_msg_port_handler`] now owns a real `AllocSignal`'d
//! bit (freed by `DeleteMsgPort`); the embedded `pr_MsgPort` and
//! Intuition's window ports still carry the placeholder and are never
//! signalled. [`WaitPort`] peeks the first message *without* dequeuing
//! it; on an empty port it blocks the calling task on the port's bit
//! like `Wait` does (running a pending timer request if nothing else is
//! runnable), and fails loudly only on a true deadlock or a port with no
//! real bit. [`ReplyMsg`] queues onto `mn_ReplyPort` with `ln_Type` =
//! [`NT_REPLYMSG`], or, if that is `NULL`, only marks the message
//! replied. Packet replies served host-side by
//! [`crate::dospkt::handle_fs_packet`] are queued synchronously and
//! signal the reply port too, so a client may `Wait` on its bit as well
//! as `WaitPort`.
//!
//! # `AddPort`/`RemPort`/`FindPort`: the public port list
//!
//! `AddPort` puts a port on `ExecBase.PortList` (at the real offset, so
//! guest code may walk it), ordered by `ln_Pri` like every other exec
//! list, and `FindPort` searches it by name (`ln_Name`, case-sensitive,
//! first match) -- the rendezvous a program such as a server uses to see
//! whether another instance of itself is running. Once, this was a
//! minimal stand-in (`FindPort` always returned `NULL`), on the reasoning
//! that a single-process CLI runtime has no one to find; with several
//! tasks in one run (`CreateNewProc`, `SystemTagList` with `SYS_Asynch`) a
//! program and its own background server do rendezvous, so the list is
//! real. `AddPort` also initializes the port's message list, as the
//! autodoc says ("automatically handled by AddPort()"). `RemPort` takes
//! the port off only if it is on the list, so a second `RemPort` (or one
//! of a port never added) leaves the list alone where real exec would
//! corrupt it. The ports this runtime makes itself (a process's
//! `pr_MsgPort`, the file system handler's) are not public and are not
//! on the list.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{
    DispatchError, EXEC_BASE_RESOURCELIST_OFFSET, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable,
};
use crate::guestmem::{GuestHeap, read_c_string};
use crate::lvos::exec::EXEC_LVOS;
use crate::memory::AddressSpace;

// --- struct Node field offsets (bytes from the node's own address) ---

/// `ln_Succ`: `APTR`, offset 0.
pub const LN_SUCC: u32 = 0;
/// `ln_Pred`: `APTR`, offset 4.
pub const LN_PRED: u32 = 4;
/// `ln_Type`: `UBYTE`, offset 8.
pub const LN_TYPE: u32 = 8;
/// `ln_Pri`: `BYTE` (signed), offset 9.
pub const LN_PRI: u32 = 9;
/// `ln_Name`: `char *`, offset 10.
pub const LN_NAME: u32 = 10;
/// `sizeof(struct Node)`.
pub const NODE_SIZE: u32 = 14;

// --- struct List field offsets (bytes from the list header's own
// address) ---

/// `lh_Head`: `struct Node *`, offset 0.
pub const LH_HEAD: u32 = 0;
/// `lh_Tail`: `struct Node *`, offset 4.
pub const LH_TAIL: u32 = 4;
/// `lh_TailPred`: `struct Node *`, offset 8.
pub const LH_TAILPRED: u32 = 8;
/// `lh_Type`: `UBYTE`, offset 12.
pub const LH_TYPE: u32 = 12;
/// `lh_pad`: `UBYTE`, offset 13.
pub const LH_PAD: u32 = 13;
/// `sizeof(struct List)` (and `sizeof(struct MinList)` -- identical
/// layout for the fields this module touches).
pub const LIST_SIZE: u32 = 14;

// --- struct MsgPort field offsets ---

/// `mp_Node`: `struct Node`, offset 0 (so a `MsgPort` pointer and its
/// embedded node's address are the same value).
pub const MP_NODE: u32 = 0;
/// `mp_Flags`: `UBYTE`, offset 14.
pub const MP_FLAGS: u32 = 14;
/// `mp_SigBit`: `UBYTE`, offset 15.
pub const MP_SIGBIT: u32 = 15;
/// `mp_SigTask`: `void *`, offset 16.
pub const MP_SIGTASK: u32 = 16;
/// `mp_MsgList`: `struct List`, offset 20.
pub const MP_MSGLIST: u32 = 20;
/// `sizeof(struct MsgPort)`.
pub const MSGPORT_SIZE: u32 = MP_MSGLIST + LIST_SIZE;

// --- struct Message field offsets ---

/// `mn_Node`: `struct Node`, offset 0.
pub const MN_NODE: u32 = 0;
/// `mn_ReplyPort`: `struct MsgPort *`, offset 14.
pub const MN_REPLYPORT: u32 = 14;
/// `mn_Length`: `UWORD`, offset 18.
pub const MN_LENGTH: u32 = 18;
/// `sizeof(struct Message)`: the least `CreateIORequest` accepts.
const MESSAGE_SIZE: u32 = 20;
/// `sizeof(struct Message)` (the fixed header; real messages typically
/// embed extra payload fields after this, which this module never
/// touches).
pub const MESSAGE_HEADER_SIZE: u32 = 20;

// --- exec node types this module writes (a subset of `<exec/nodes.h>`'s
// `NT_*` constants -- only the ones message ports actually use) ---

/// `NT_MSGPORT` (4).
pub const NT_MSGPORT: u8 = 4;
/// `NT_MESSAGE` (5).
pub const NT_MESSAGE: u8 = 5;
/// `NT_REPLYMSG` (7).
pub const NT_REPLYMSG: u8 = 7;

/// `mp_Flags` value for "signal `mp_SigTask` with `mp_SigBit`" -- the
/// default action (see [`signal_port_task`]).
pub const PA_SIGNAL: u8 = 0;

/// `mp_Flags` value for "reply by `Cause()`ing the software interrupt
/// in `mp_SoftInt`" (`<exec/ports.h>`).
pub const PA_SOFTINT: u8 = 1;

/// Mask of the `PF_ACTION` field in `mp_Flags` (`<exec/ports.h>`): the
/// low two bits select [`PA_SIGNAL`] (0), `PA_SOFTINT` (1) or
/// `PA_IGNORE` (2).
pub const PF_ACTION: u8 = 3;

/// Placeholder `mp_SigBit` that [`init_msg_port_fields`] writes: "no
/// real signal bit". Ports made by [`create_msg_port_handler`] get a
/// real `AllocSignal`'d bit instead; the embedded `pr_MsgPort` and
/// Intuition's window ports keep this. See the module docs' message-port
/// section.
pub const MSGPORT_SIGBIT_PLACEHOLDER: u8 = 0;

/// The task and signal bit a message arriving at `port` signals: `None`
/// for a port that doesn't signal (`PA_IGNORE`/`PA_SOFTINT`), one with no
/// real allocated bit, or no task. Shared by [`signal_port_task`] and
/// `WaitIO`, which consumes the same bit.
pub(crate) fn port_signal_target<M: AddressSpace + ?Sized>(
    mem: &M,
    port: u32,
) -> Option<(u32, u8)> {
    if mem.read_u8(port + MP_FLAGS) & PF_ACTION != PA_SIGNAL {
        return None;
    }
    let task = mem.read_u32(port + MP_SIGTASK);
    let bit = mem.read_u8(port + MP_SIGBIT);
    (task != 0 && bit != MSGPORT_SIGBIT_PLACEHOLDER && bit < 32).then_some((task, bit))
}

/// What real `PutMsg` does after queueing -- its arrival action. If the
/// port's action is [`PA_SIGNAL`] and `mp_SigTask` is set, it `Signal`s
/// that task with `1 << mp_SigBit`, which is what wakes a task blocked in
/// `Wait` (or in [`WaitPort`]) on the port. If it is [`PA_SOFTINT`], it
/// `Cause()`s the `struct Interrupt` in `mp_SoftInt` (`<exec/ports.h>`:
/// an alias of `mp_SigTask`; NDK 3.2 `exec.doc` `PutMsg`: "cause a
/// software interrupt (specified by MP_SIGTASK)"). That queues it here;
/// [`crate::dispatch::Runtime::run`] runs it as soon as the library call
/// that delivered the message returns (issue #463). `PA_IGNORE` ports are
/// left alone.
///
/// Skips a port whose `mp_SigBit` is [`MSGPORT_SIGBIT_PLACEHOLDER`] --
/// the embedded `pr_MsgPort` and Intuition's window ports carry no
/// real allocated bit (bits 0-15 are pre-allocated system bits that
/// `AllocSignal` never hands out, so bit 0 can never be a genuine port
/// bit) -- and a task this runtime doesn't know about, so a stale or
/// garbage `mp_SigTask` can't make the host write through it.
///
/// Before issue #359 `PutMsg`/`ReplyMsg` only queued, so a task
/// waiting on a port's bit was never woken by another task's message.
pub(crate) fn signal_port_task<M: AddressSpace + ?Sized>(
    mem: &mut M,
    tasks: &mut crate::taskswitch::TaskScheduler,
    port: u32,
) {
    // A task waiting for a handler's reply here ([`crate::dosguest`]) is parked
    // on the scheduler, so it is woken as well as signalled: the message may
    // be some other one, which it leaves queued and waits on.
    if let Some(wait) = tasks.reply_waiter(port) {
        tasks.wake_pipe(wait);
    }
    if mem.read_u8(port + MP_FLAGS) & PF_ACTION == PA_SOFTINT {
        let node = mem.read_u32(port + MP_SIGTASK);
        if node != 0 {
            tasks.softints.queue_from_port(mem, port, node);
        }
        return;
    }
    let Some((task, bit)) = port_signal_target(mem, port) else {
        return;
    };
    let current = tasks.current();
    if task != current && !tasks.is_known(task) {
        return;
    }
    let recvd = mem.read_u32(task + crate::exectask::TC_SIGRECVD) | (1u32 << bit);
    mem.write_u32(task + crate::exectask::TC_SIGRECVD, recvd);
    if task != current {
        tasks.wake_if_signal_matches(task, recvd);
    }
}

/// Reserves a real signal bit on `task` for a new port, exactly like
/// real `CreateMsgPort`'s `AllocSignal(-1)` (same search order as
/// `AllocSignal`: the highest free bit). `None` when every bit is taken.
fn alloc_port_signal<M: AddressSpace + ?Sized>(mem: &mut M, task: u32) -> Option<u8> {
    let alloc = mem.read_u32(task + crate::exectask::TC_SIGALLOC);
    let bit = (0..32u8).rev().find(|&b| alloc & (1 << b) == 0)?;
    mem.write_u32(task + crate::exectask::TC_SIGALLOC, alloc | (1 << bit));
    // As AllocSignal: a freshly allocated signal starts out cleared.
    let recvd = mem.read_u32(task + crate::exectask::TC_SIGRECVD);
    mem.write_u32(task + crate::exectask::TC_SIGRECVD, recvd & !(1 << bit));
    Some(bit)
}

/// Initializes a `struct List`/`struct MinList` header at `list` as an
/// empty list, exactly matching the real `NewList()` macro's sentinel
/// trick (see the module docs). `lh_Type`/`lh_pad` are zeroed; callers
/// that care about a specific `lh_Type` (real `CreateMsgPort` sets its
/// `mp_MsgList.lh_Type`, for instance) write it themselves afterward --
/// `NewList()` itself doesn't touch `lh_Type` either.
///
/// Exposed as `pub` (per this module's design) so any future module
/// needing a fresh guest list header doesn't have to duplicate the
/// sentinel setup: there is no `NewList` LVO to register a handler for
/// (it's an `amiga.lib` macro, not a real library call), so this is the
/// only place the logic lives.
pub fn init_list_header<M: AddressSpace + ?Sized>(mem: &mut M, list: u32) {
    mem.write_u32(list + LH_HEAD, list + LH_TAIL);
    mem.write_u32(list + LH_TAIL, 0);
    mem.write_u32(list + LH_TAILPRED, list + LH_HEAD);
    mem.write_u8(list + LH_TYPE, 0);
    mem.write_u8(list + LH_PAD, 0);
}

/// `AddHead` (LVO -240): links `node` in as the new first node of `list`.
fn add_head_impl<M: AddressSpace>(mem: &mut M, list: u32, node: u32) {
    let succ = mem.read_u32(list + LH_HEAD);
    mem.write_u32(node + LN_SUCC, succ);
    mem.write_u32(node + LN_PRED, list + LH_HEAD);
    mem.write_u32(succ + LN_PRED, node);
    mem.write_u32(list + LH_HEAD, node);
}

/// `AddTail` (LVO -246): links `node` in as the new last node of `list`.
/// `pub(crate)` so [`crate::dispatch::write_library_list_nodes`] can
/// build `ExecBase.LibList` out of the same primitive the real `AddTail`
/// handler uses, rather than duplicating the link-list splicing logic.
pub(crate) fn add_tail_impl<M: AddressSpace + ?Sized>(mem: &mut M, list: u32, node: u32) {
    let pred = mem.read_u32(list + LH_TAILPRED);
    mem.write_u32(node + LN_SUCC, list + LH_TAIL);
    mem.write_u32(node + LN_PRED, pred);
    mem.write_u32(pred + LN_SUCC, node);
    mem.write_u32(list + LH_TAILPRED, node);
}

/// `Remove` (LVO -252): unlinks `node` from whichever list it's currently
/// on (determined purely from its own `ln_Succ`/`ln_Pred`, per real
/// `Remove`'s contract -- it doesn't take a list argument at all).
pub(crate) fn remove_impl<M: AddressSpace + ?Sized>(mem: &mut M, node: u32) {
    let pred = mem.read_u32(node + LN_PRED);
    let succ = mem.read_u32(node + LN_SUCC);
    mem.write_u32(pred + LN_SUCC, succ);
    mem.write_u32(succ + LN_PRED, pred);
}

/// Takes `msg` off `port`'s queue if it is there, and says whether it was;
/// any other message is left queued.
pub(crate) fn take_msg_impl<M: AddressSpace>(mem: &mut M, port: u32, msg: u32) -> bool {
    let mut node = mem.read_u32(port + MP_MSGLIST + LH_HEAD);
    // Bounded like every other walk of a guest list (issue #361): a queue
    // that loops back on itself must not hang the host.
    for _ in 0..crate::guestmem::MAX_GUEST_LIST_WALK {
        if mem.read_u32(node + LN_SUCC) == 0 {
            break;
        }
        if node == msg {
            remove_impl(mem, node);
            return true;
        }
        node = mem.read_u32(node + LN_SUCC);
    }
    false
}

/// `RemHead` (LVO -258): unlinks and returns the first node of `list`, or
/// `0` if the list is empty.
fn rem_head_impl<M: AddressSpace>(mem: &mut M, list: u32) -> u32 {
    let node = mem.read_u32(list + LH_HEAD);
    if mem.read_u32(node + LN_SUCC) == 0 {
        return 0;
    }
    remove_impl(mem, node);
    node
}

/// `RemTail` (LVO -264): unlinks and returns the last node of `list`, or
/// `0` if the list is empty.
fn rem_tail_impl<M: AddressSpace>(mem: &mut M, list: u32) -> u32 {
    let node = mem.read_u32(list + LH_TAILPRED);
    if mem.read_u32(node + LN_PRED) == 0 {
        return 0;
    }
    remove_impl(mem, node);
    node
}

/// `Insert` (LVO -234): links `node` into `list` immediately after
/// `pred`, or -- per the Autodoc -- as the new head if `pred` is `NULL`.
fn insert_impl<M: AddressSpace>(mem: &mut M, list: u32, node: u32, pred: u32) {
    if pred == 0 {
        add_head_impl(mem, list, node);
        return;
    }
    let succ = mem.read_u32(pred + LN_SUCC);
    mem.write_u32(node + LN_SUCC, succ);
    mem.write_u32(node + LN_PRED, pred);
    mem.write_u32(pred + LN_SUCC, node);
    mem.write_u32(succ + LN_PRED, node);
}

/// `Enqueue` (LVO -270): inserts `node` into `list`, ordered by
/// `ln_Pri` (a signed byte, higher sorts earlier), after every existing
/// node with a priority `>= node`'s (i.e. FIFO order among nodes sharing
/// the same priority) and before the first node with a strictly lower
/// priority.
pub(crate) fn enqueue_impl<M: AddressSpace>(mem: &mut M, list: u32, node: u32) {
    let pri = mem.read_u8(node.wrapping_add(LN_PRI)) as i8;
    let mut next = mem.read_u32(list + LH_HEAD);
    // Bounded: a cyclic list (a node added twice) would never reach the
    // tail. Past the cap the node is inserted where the walk stopped.
    for _ in 0..crate::guestmem::MAX_GUEST_LIST_WALK {
        let succ = mem.read_u32(next.wrapping_add(LN_SUCC));
        if succ == 0 {
            break;
        }
        let next_pri = mem.read_u8(next.wrapping_add(LN_PRI)) as i8;
        if pri > next_pri {
            break;
        }
        next = succ;
    }
    let pred = mem.read_u32(next + LN_PRED);
    insert_impl(mem, list, node, pred);
}

/// `FindName` (LVO -276): searches `list` (or, per the real API's loose
/// `struct List *` typing, a previously-found `struct Node *` to resume a
/// search from -- see the module docs) for the first node whose `ln_Name`
/// case-sensitively equals `name`. Returns that node's address, or `0` if
/// not found.
pub(crate) fn find_name_impl<M: AddressSpace>(mem: &M, list: u32, name: &[u8]) -> u32 {
    let mut node = mem.read_u32(list + LH_HEAD);
    // Bounded like `enqueue_impl`: a cyclic list reads as "not found".
    for _ in 0..crate::guestmem::MAX_GUEST_LIST_WALK {
        let succ = mem.read_u32(node.wrapping_add(LN_SUCC));
        if succ == 0 {
            return 0;
        }
        let name_ptr = mem.read_u32(node.wrapping_add(LN_NAME));
        if name_ptr != 0 && read_c_string(mem, name_ptr) == name {
            return node;
        }
        node = succ;
    }
    0
}

fn add_head_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let node = ctx.cpu.address_register(AddressRegister(1));
    add_head_impl(ctx.mem, list, node);
    Ok(())
}

fn add_tail_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let node = ctx.cpu.address_register(AddressRegister(1));
    add_tail_impl(ctx.mem, list, node);
    Ok(())
}

fn remove_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let node = ctx.cpu.address_register(AddressRegister(1));
    remove_impl(ctx.mem, node);
    Ok(())
}

fn rem_head_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let node = rem_head_impl(ctx.mem, list);
    ctx.cpu.set_data_register(DataRegister(0), node);
    Ok(())
}

fn rem_tail_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let node = rem_tail_impl(ctx.mem, list);
    ctx.cpu.set_data_register(DataRegister(0), node);
    Ok(())
}

fn insert_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let node = ctx.cpu.address_register(AddressRegister(1));
    let pred = ctx.cpu.address_register(AddressRegister(2));
    insert_impl(ctx.mem, list, node, pred);
    Ok(())
}

fn enqueue_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let node = ctx.cpu.address_register(AddressRegister(1));
    enqueue_impl(ctx.mem, list, node);
    Ok(())
}

fn find_name_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    let name_ptr = ctx.cpu.address_register(AddressRegister(1));
    let name = read_c_string(ctx.mem, name_ptr);
    let found = find_name_impl(ctx.mem, list, &name);
    ctx.cpu.set_data_register(DataRegister(0), found);
    Ok(())
}

/// `PutMsg` (LVO -366): queues `message` onto `port`'s `mp_MsgList` (an
/// ordinary `AddTail`) and sets its `ln_Type` to `ln_type`. Shared by
/// [`put_msg_handler`] (`ln_type` = [`NT_MESSAGE`]),
/// [`reply_msg_handler`]'s non-`NULL`-reply-port path (`ln_type` =
/// [`NT_REPLYMSG`]), and [`crate::dospkt::handle_fs_packet`]'s
/// `ReplyPkt`-equivalent reply.
pub(crate) fn put_msg_impl<M: AddressSpace + ?Sized>(
    mem: &mut M,
    port: u32,
    message: u32,
    ln_type: u8,
) {
    add_tail_impl(mem, port + MP_MSGLIST, message);
    mem.write_u8(message + LN_TYPE, ln_type);
}

/// `PutMsg`'s handler, with one interception: a message sent to the
/// filesystem or console handler port (one of which every non-`NIL:`
/// `FileHandle`'s `fh_Type` names -- see `dosfile.rs`'s `FH_TYPE_OFFSET` doc) is a
/// `DosPacket` for a handler process this runtime doesn't have, so it's
/// serviced synchronously host-side instead of queued: by the time this
/// `PutMsg` returns, the packet's reply is already waiting on its
/// `dp_Port`, which is exactly what makes a packet-level client's
/// `GetMsg`-then-`WaitPort` loop terminate without anything ever
/// needing to block (see [`crate::dospkt::handle_fs_packet`]).
fn put_msg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(0));
    let message = ctx.cpu.address_register(AddressRegister(1));
    if ctx.dos.is_host_handler_port(port) {
        return crate::dospkt::handle_fs_packet(ctx, port, message);
    }
    put_msg_impl(ctx.mem, port, message, NT_MESSAGE);
    signal_port_task(ctx.mem, ctx.tasks, port);
    Ok(())
}

fn get_msg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(0));
    let message = rem_head_impl(ctx.mem, port + MP_MSGLIST);
    ctx.cpu.set_data_register(DataRegister(0), message);
    Ok(())
}

/// `WaitPort` (LVO -384: `A0` = `struct MsgPort*`). `D0` = the first
/// message at the port, *without* dequeuing it (unlike [`GetMsg`],
/// which does) -- see this module's doc comment for the full contract,
/// including why an empty port fails loudly here instead of blocking.
/// Found missing while running the real `AmiSnap` binary (Simon's own
/// project, `~/src/amisnap`), which waits on its own reply port after
/// `PutMsg`ing a request to itself synchronously (so the port is
/// already non-empty by the time `WaitPort` runs).
fn wait_port_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(0));
    let list = port + MP_MSGLIST;
    ctx.timers.fire_due(ctx.mem, ctx.tasks);

    loop {
        let node = ctx.mem.read_u32(list + LH_HEAD);
        if ctx.mem.read_u32(node + LN_SUCC) != 0 {
            // If we got here by being woken from our own block (the
            // `tc_SigWait` we left), real `Wait` has consumed the port's
            // bit and cleared `tc_SigWait` by now.
            let task = ctx.current_task;
            let bit = ctx.mem.read_u8(port + MP_SIGBIT);
            if bit < 32
                && bit != MSGPORT_SIGBIT_PLACEHOLDER
                && ctx.mem.read_u32(task + crate::exectask::TC_SIGWAIT) == 1u32 << bit
            {
                let recvd = ctx.mem.read_u32(task + crate::exectask::TC_SIGRECVD);
                ctx.mem
                    .write_u32(task + crate::exectask::TC_SIGRECVD, recvd & !(1u32 << bit));
                ctx.mem.write_u32(task + crate::exectask::TC_SIGWAIT, 0);
            }
            ctx.cpu.set_data_register(DataRegister(0), node);
            return Ok(());
        }

        let bit = ctx.mem.read_u8(port + MP_SIGBIT);
        let fail = |message: String| DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -384,
            handler_name: "WaitPort".to_string(),
            message,
        };
        if bit == MSGPORT_SIGBIT_PLACEHOLDER || bit >= 32 {
            // Nothing could ever signal this port, so blocking on it
            // would be a permanent hang.
            return Err(fail(format!(
                "WaitPort({port:#010x}) on an empty port with no allocated signal bit \
                 (mp_SigBit = {bit}): nothing could ever wake it"
            )));
        }

        // Real WaitPort is `while (empty) Wait(1 << mp_SigBit)`, and
        // `Wait` consumes the bit it returns on: a leftover bit from a
        // message that's already been taken must not satisfy this wait.
        let task = ctx.current_task;
        let mask = 1u32 << bit;
        let recvd = ctx.mem.read_u32(task + crate::exectask::TC_SIGRECVD);
        ctx.mem
            .write_u32(task + crate::exectask::TC_SIGRECVD, recvd & !mask);
        ctx.mem.write_u32(task + crate::exectask::TC_SIGWAIT, mask);

        // Block like `Wait` does: the wake re-traps into this call, which
        // re-checks the list from the top. A pending software interrupt
        // runs first, as for `Wait`.
        if crate::execint::retry_after_softints(ctx)? {
            ctx.mem.write_u32(task + crate::exectask::TC_SIGWAIT, 0);
            return Ok(());
        }
        if ctx
            .tasks
            .block_current_on_signal(ctx.cpu, ctx.mem, ctx.trap_pc, mask)
            .is_ok()
        {
            return Ok(());
        }
        // No other task is runnable: a pending timer request may be the
        // only thing left that can deliver a message (the timer.device
        // reply-port idiom); otherwise this is a real deadlock.
        if !ctx.timers.fire_earliest(ctx.mem, ctx.tasks) {
            ctx.mem.write_u32(task + crate::exectask::TC_SIGWAIT, 0);
            return Err(fail(format!(
                "WaitPort({port:#010x}) would deadlock: the port is empty, no other task \
                 is runnable and no timer request is pending"
            )));
        }
    }
}

fn reply_msg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let message = ctx.cpu.address_register(AddressRegister(1));
    let reply_port = ctx.mem.read_u32(message + MN_REPLYPORT);
    if reply_port != 0 {
        put_msg_impl(ctx.mem, reply_port, message, NT_REPLYMSG);
        signal_port_task(ctx.mem, ctx.tasks, reply_port);
    } else {
        // No reply port: real ReplyMsg still marks the message as
        // replied but has nowhere to deliver it -- see the module docs.
        ctx.mem.write_u8(message + LN_TYPE, NT_REPLYMSG);
    }
    Ok(())
}

/// `CreateMsgPort` (LVO -666): allocates and initializes a `struct
/// MsgPort` on the guest heap. Returns its address in `D0`, or `0` if the
/// heap is exhausted. See the module docs for the `mp_Flags`/`mp_SigBit`/
/// `mp_SigTask` simplifications.
fn create_msg_port_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = match ctx.heap.alloc(&mut *ctx.mem, MSGPORT_SIZE) {
        Ok(addr) => addr,
        Err(_) => {
            // Real CreateMsgPort returns NULL on failure (e.g.
            // AllocSignal exhaustion); the analogous failure here is
            // guest heap exhaustion, treated the same way.
            ctx.cpu.set_data_register(DataRegister(0), 0);
            return Ok(());
        }
    };
    init_msg_port_fields(ctx.mem, port, ctx.current_task);
    // Real CreateMsgPort AllocSignal(-1)s a bit for the port (NULL when
    // none is left) and a `Wait(1 << mp_SigBit)` depends on it.
    let Some(bit) = alloc_port_signal(ctx.mem, ctx.current_task) else {
        ctx.heap.free(port).expect("just-allocated MsgPort is live");
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    ctx.mem.write_u8(port + MP_SIGBIT, bit);
    // After the field initialisation, never before: those writes heal
    // shadow bytes, so poisoning first would flag this handler's own
    // setup. `false` because the block is initialised by the time we
    // get here. See `crate::execmem::poison_allocation_edges`.
    crate::execmem::poison_allocation_edges(ctx, port, false);
    ctx.cpu.set_data_register(DataRegister(0), port);
    Ok(())
}

/// Initializes a `struct MsgPort` at `port` in place -- shared by
/// [`create_msg_port_handler`] (a heap-allocated, standalone port) and
/// [`crate::exectask::create_current_task`] (the fake current process's
/// own embedded `pr_MsgPort`, at a fixed offset within its `struct
/// Process`, not a separate allocation). See the module docs for the
/// `mp_Flags`/`mp_SigBit`/`mp_SigTask` simplifications.
pub(crate) fn init_msg_port_fields<M: AddressSpace + ?Sized>(mem: &mut M, port: u32, owner: u32) {
    // mp_Node: not yet linked onto any list (ln_Succ/ln_Pred left 0),
    // type NT_MSGPORT, default priority 0, no name.
    mem.write_u32(port + LN_SUCC, 0);
    mem.write_u32(port + LN_PRED, 0);
    mem.write_u8(port + LN_TYPE, NT_MSGPORT);
    mem.write_u8(port + LN_PRI, 0);
    mem.write_u32(port + LN_NAME, 0);

    mem.write_u8(port + MP_FLAGS, PA_SIGNAL);
    mem.write_u8(port + MP_SIGBIT, MSGPORT_SIGBIT_PLACEHOLDER);
    mem.write_u32(port + MP_SIGTASK, owner);

    init_list_header(mem, port + MP_MSGLIST);
}

/// `DeleteMsgPort` (LVO -672): frees a port allocated by
/// [`create_msg_port_handler`]. `NULL` is a legal no-op, matching real
/// `DeleteMsgPort`'s documented behavior.
fn delete_msg_port_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(0));
    if port == 0 {
        return Ok(());
    }
    // FreeSignal the bit CreateMsgPort reserved -- on the *calling* task,
    // as real DeleteMsgPort does, not whatever `mp_SigTask` now says.
    let bit = ctx.mem.read_u8(port + MP_SIGBIT);
    if bit != MSGPORT_SIGBIT_PLACEHOLDER && bit < 32 {
        let task = ctx.current_task;
        let alloc = ctx.mem.read_u32(task + crate::exectask::TC_SIGALLOC);
        ctx.mem
            .write_u32(task + crate::exectask::TC_SIGALLOC, alloc & !(1 << bit));
    }
    crate::execmem::poison_freed_block(ctx, port);
    ctx.heap
        .free(port)
        .map_err(|e| DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -672,
            handler_name: "DeleteMsgPort".to_string(),
            message: format!(
                "DeleteMsgPort called on {port:#010x}, which isn't a currently-live \
             CreateMsgPort allocation (never allocated, already deleted, or not a \
             MsgPort pointer at all): {e}"
            ),
        })
}

/// `CreateIORequest` (LVO -654: `A0` = reply `MsgPort*`, `D0` = size).
/// `D0` = a zeroed `size`-byte block, with `io_Message.mn_Node.ln_Type`
/// set to [`NT_MESSAGE`], `mn_Length` to `size` (so
/// [`delete_io_request_handler`] knows how much to free without a
/// separate size-tracking table), and `mn_ReplyPort` to `A0` -- or `0`
/// if the guest heap is exhausted. Found missing while running the
/// real `PhxAss` assembler, which builds a `timerequest` this way.
fn create_io_request_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(0));
    let size = ctx.cpu.data_register(DataRegister(0));
    let addr = create_io_request(ctx.heap, ctx.mem, port, size).unwrap_or(0);
    if addr != 0 {
        // Poisoned here rather than inside `create_io_request`, which
        // takes `heap`/`mem` separately and so has no `HandlerContext`
        // to reach the shadow map through. After its zeroing and field
        // writes, per `poison_allocation_edges`' ordering rule.
        crate::execmem::poison_allocation_edges(ctx, addr, false);
    }
    ctx.cpu.set_data_register(DataRegister(0), addr);
    Ok(())
}

/// Core of `CreateIORequest`: allocates and initializes a zeroed
/// `size`-byte block. `None` if the guest heap is exhausted.
fn create_io_request(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    port: u32,
    size: u32,
) -> Option<u32> {
    // NDK 3.2 exec.doc: the size "must be at least as large as a `struct
    // Message`", and a NULL reply port makes the call fail. A smaller block
    // would have the header writes below land past its end.
    if port == 0 || size < MESSAGE_SIZE {
        return None;
    }
    let addr = heap.alloc(&mut *mem, size).ok()?;
    for i in 0..size {
        mem.write_u8(addr.wrapping_add(i), 0);
    }
    mem.write_u8(addr + LN_TYPE, NT_MESSAGE);
    mem.write_u16(addr + MN_LENGTH, size as u16);
    mem.write_u32(addr + MN_REPLYPORT, port);
    Some(addr)
}

/// `DeleteIORequest` (LVO -660: `A0` = `IORequest*` from
/// [`create_io_request_handler`]). No return value. `NULL` is a legal
/// no-op, matching real `DeleteIORequest`.
fn delete_io_request_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.address_register(AddressRegister(0));
    if addr == 0 {
        return Ok(());
    }
    // The request may be a timer one still counting down (`DeleteIORequest` is
    // the usual way such a request goes): its entry must not outlive it.
    let size = ctx.heap.size_of_live_alloc(addr).unwrap_or(1);
    ctx.timers.remove_within(addr, size);
    crate::execmem::poison_freed_block(ctx, addr);
    ctx.heap
        .free(addr)
        .map_err(|e| DispatchError::HandlerFailed {
            library: "exec.library".to_string(),
            lvo: -660,
            handler_name: "DeleteIORequest".to_string(),
            message: format!(
                "DeleteIORequest called on {addr:#010x}, which isn't a currently-live \
                 CreateIORequest allocation (never allocated, already deleted, or not an \
                 IORequest pointer at all): {e}"
            ),
        })
}

/// Guest address of `ExecBase.PortList`.
const PORT_LIST_ADDR: u32 = EXEC_LIBRARY_BASE + crate::dispatch::EXEC_BASE_PORTLIST_OFFSET;

/// `AddPort`'s work: makes `port` a `NT_MSGPORT`, initializes its message
/// list (autodoc: "This is automatically handled by AddPort()") and
/// enqueues it by priority on `list`.
pub(crate) fn add_port_impl<M: AddressSpace>(mem: &mut M, list: u32, port: u32) {
    // A port already on the list stays as it is: enqueueing it again would
    // link the node to itself, and re-initializing its message list would
    // drop what is queued on it. (Real exec corrupts the list here.)
    if is_on_list(mem, list, port) {
        return;
    }
    mem.write_u8(port + LN_TYPE, NT_MSGPORT);
    init_list_header(mem, port + MP_MSGLIST);
    enqueue_impl(mem, list, port);
}

/// Whether `node` is on `list`.
fn is_on_list<M: AddressSpace>(mem: &M, list: u32, node: u32) -> bool {
    let mut at = mem.read_u32(list + LH_HEAD);
    for _ in 0..crate::guestmem::MAX_GUEST_LIST_WALK {
        let succ = mem.read_u32(at.wrapping_add(LN_SUCC));
        if succ == 0 {
            return false;
        }
        if at == node {
            return true;
        }
        at = succ;
    }
    false
}

/// `RemPort`'s work: takes `port` off `list` if it is on it, and says
/// whether it was. Real exec unlinks blindly, which corrupts the list for a
/// port that is not on it; the walk costs a few reads.
pub(crate) fn rem_port_impl<M: AddressSpace>(mem: &mut M, list: u32, port: u32) -> bool {
    if !is_on_list(mem, list, port) {
        return false;
    }
    remove_impl(mem, port);
    true
}

/// `AddPort` (LVO -354, `A1` = port): see the module docs' "public port
/// list" section.
fn add_port_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(1));
    add_port_impl(ctx.mem, PORT_LIST_ADDR, port);
    Ok(())
}

/// `RemPort` (LVO -360, `A1` = port).
fn rem_port_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.address_register(AddressRegister(1));
    rem_port_impl(ctx.mem, PORT_LIST_ADDR, port);
    Ok(())
}

/// `FindPort` (LVO -390, `A1` = name): `D0` = the first public port of
/// that name, or `NULL`.
fn find_port_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = read_c_string(ctx.mem, ctx.cpu.address_register(AddressRegister(1)));
    let port = find_name_impl(ctx.mem, PORT_LIST_ADDR, &name);
    ctx.cpu.set_data_register(DataRegister(0), port);
    Ok(())
}

/// Guest address of `ExecBase.ResourceList`.
const RESOURCE_LIST_ADDR: u32 = EXEC_LIBRARY_BASE + EXEC_BASE_RESOURCELIST_OFFSET;

/// `AddResource` (LVO -486): `A1` = resource (any structure starting with
/// a named `struct Node`). Enqueues it onto `ExecBase.ResourceList` by
/// priority; like real exec it doesn't touch `ln_Type`. No built-in
/// resources are pre-installed, so only guest-added ones are findable.
fn add_resource_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let resource = ctx.cpu.address_register(AddressRegister(1));
    enqueue_impl(ctx.mem, RESOURCE_LIST_ADDR, resource);
    Ok(())
}

/// `RemResource` (LVO -492): `A1` = resource. Unlinks it from whichever
/// list it is on (real `RemResource` is just `Remove`).
fn rem_resource_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let resource = ctx.cpu.address_register(AddressRegister(1));
    remove_impl(ctx.mem, resource);
    Ok(())
}

/// `OpenResource` (LVO -498): `A1` = name. Returns the first
/// `ResourceList` node with that (case-sensitive) name in `D0`, or `0`.
/// A resource this runtime doesn't model (`misc.resource`, `cia.resource`,
/// ...) is simply absent, so programs probing for one see `NULL`;
/// `battclock.resource` is on the list from startup (see
/// [`crate::battclock`]), and a guest can `AddResource` its own.
///
/// Fills in `call_detail` either way, so `--snoop` shows resource opens
/// alongside the library and file opens it already logs -- the gcc
/// startup code opens resources from the same `__LIB_LIST__` walk as
/// its libraries (issue #278), and a trace that showed only half of
/// that walk would be a confusing thing to debug against.
fn open_resource_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(1));
    let name = read_c_string(ctx.mem, name_ptr);
    let node = find_name_impl(ctx.mem, RESOURCE_LIST_ADDR, &name);
    let shown = String::from_utf8_lossy(&name).into_owned();
    *ctx.call_detail = Some(if node == 0 {
        format!("resource \"{shown}\" -> NOT FOUND")
    } else {
        format!("resource \"{shown}\" -> base {node:#010x}")
    });
    ctx.cpu.set_data_register(DataRegister(0), node);
    Ok(())
}

/// Registers every implemented list/node and message-port
/// `exec.library` handler onto [`EXEC_LIBRARY_BASE`], looked up by name
/// through [`EXEC_LVOS`], following [`crate::execmem::
/// register_execmem_handlers`]'s registration pattern. Called
/// unconditionally from [`crate::dispatch::Runtime::new`].
pub fn register_execlist_handlers<C: Cpu + 'static>(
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
    reg!("AddHead", add_head_handler::<C>);
    reg!("AddTail", add_tail_handler::<C>);
    reg!("Remove", remove_handler::<C>);
    reg!("RemHead", rem_head_handler::<C>);
    reg!("RemTail", rem_tail_handler::<C>);
    reg!("Insert", insert_handler::<C>);
    reg!("Enqueue", enqueue_handler::<C>);
    reg!("FindName", find_name_handler::<C>);
    reg!("PutMsg", put_msg_handler::<C>);
    reg!("GetMsg", get_msg_handler::<C>);
    reg!("WaitPort", wait_port_handler::<C>);
    reg!("ReplyMsg", reply_msg_handler::<C>);
    reg!("CreateMsgPort", create_msg_port_handler::<C>);
    reg!("DeleteMsgPort", delete_msg_port_handler::<C>);
    reg!("CreateIORequest", create_io_request_handler::<C>);
    reg!("DeleteIORequest", delete_io_request_handler::<C>);
    reg!("AddPort", add_port_handler::<C>);
    reg!("RemPort", rem_port_handler::<C>);
    reg!("FindPort", find_port_handler::<C>);
    reg!("AddResource", add_resource_handler::<C>);
    reg!("RemResource", rem_resource_handler::<C>);
    reg!("OpenResource", open_resource_handler::<C>);
}

#[cfg(test)]
#[allow(clippy::vec_init_then_push)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::FlatMemory;

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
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

    /// `movea.l #EXEC_LIBRARY_BASE,a6` -- `Runtime::new` seeds A6 with
    /// `DOS_LIBRARY_BASE` (a Phase 1 compatibility shim), but these tests
    /// need A6 = `EXEC_LIBRARY_BASE` to call exec.library LVOs.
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

    // --- host-side list-op tests (direct memory manipulation, no CPU
    // program needed -- mirrors utility.rs's tag-list traversal tests) ---

    #[test]
    fn add_head_and_add_tail_build_expected_order() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let a = 0x200u32;
        let b = 0x220u32;
        let c = 0x240u32;
        init_list_header(&mut mem, list);

        add_tail_impl(&mut mem, list, a); // [a]
        add_tail_impl(&mut mem, list, b); // [a, b]
        add_head_impl(&mut mem, list, c); // [c, a, b]

        assert_eq!(mem.read_u32(list + LH_HEAD), c);
        assert_eq!(mem.read_u32(c + LN_SUCC), a);
        assert_eq!(mem.read_u32(a + LN_PRED), c);
        assert_eq!(mem.read_u32(a + LN_SUCC), b);
        assert_eq!(mem.read_u32(b + LN_PRED), a);
        assert_eq!(mem.read_u32(list + LH_TAILPRED), b);
        // Tail sentinel: b's ln_Succ is &lh_Tail, whose own value is 0.
        let b_succ = mem.read_u32(b + LN_SUCC);
        assert_eq!(mem.read_u32(b_succ), 0);
    }

    #[test]
    fn rem_head_and_rem_tail_empty_list_return_null() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        init_list_header(&mut mem, list);
        assert_eq!(rem_head_impl(&mut mem, list), 0);
        assert_eq!(rem_tail_impl(&mut mem, list), 0);
    }

    #[test]
    fn rem_head_rem_tail_round_trip_through_a_three_node_list() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let a = 0x200u32;
        let b = 0x220u32;
        let c = 0x240u32;
        init_list_header(&mut mem, list);
        add_tail_impl(&mut mem, list, a);
        add_tail_impl(&mut mem, list, b);
        add_tail_impl(&mut mem, list, c);

        assert_eq!(rem_head_impl(&mut mem, list), a);
        assert_eq!(rem_tail_impl(&mut mem, list), c);
        assert_eq!(rem_head_impl(&mut mem, list), b);
        assert_eq!(rem_head_impl(&mut mem, list), 0, "list should now be empty");
        assert_eq!(rem_tail_impl(&mut mem, list), 0, "list should now be empty");
    }

    #[test]
    fn remove_from_the_middle_relinks_neighbors() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let a = 0x200u32;
        let b = 0x220u32;
        let c = 0x240u32;
        init_list_header(&mut mem, list);
        add_tail_impl(&mut mem, list, a);
        add_tail_impl(&mut mem, list, b);
        add_tail_impl(&mut mem, list, c);

        remove_impl(&mut mem, b);

        assert_eq!(mem.read_u32(list + LH_HEAD), a);
        assert_eq!(mem.read_u32(a + LN_SUCC), c);
        assert_eq!(mem.read_u32(c + LN_PRED), a);
        assert_eq!(mem.read_u32(list + LH_TAILPRED), c);
    }

    #[test]
    fn insert_with_null_pred_behaves_like_add_head() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let a = 0x200u32;
        let b = 0x220u32;
        init_list_header(&mut mem, list);
        add_tail_impl(&mut mem, list, a);
        insert_impl(&mut mem, list, b, 0);
        assert_eq!(mem.read_u32(list + LH_HEAD), b);
        assert_eq!(mem.read_u32(b + LN_SUCC), a);
    }

    #[test]
    fn insert_after_a_given_pred() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let a = 0x200u32;
        let b = 0x220u32;
        let c = 0x240u32;
        init_list_header(&mut mem, list);
        add_tail_impl(&mut mem, list, a);
        add_tail_impl(&mut mem, list, c);
        insert_impl(&mut mem, list, b, a); // [a, b, c]

        assert_eq!(mem.read_u32(a + LN_SUCC), b);
        assert_eq!(mem.read_u32(b + LN_PRED), a);
        assert_eq!(mem.read_u32(b + LN_SUCC), c);
        assert_eq!(mem.read_u32(c + LN_PRED), b);
    }

    #[test]
    fn enqueue_orders_by_priority_fifo_within_priority() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        init_list_header(&mut mem, list);

        // Nodes at addresses 0x200, 0x220, 0x240, 0x260 with priorities
        // 5, 10, 5, 0 respectively, enqueued in that order. Expected
        // final order (descending priority, FIFO within a tie):
        // 0x220 (10), 0x200 (5), 0x240 (5), 0x260 (0).
        let n1 = 0x200u32; // pri 5
        let n2 = 0x220u32; // pri 10
        let n3 = 0x240u32; // pri 5
        let n4 = 0x260u32; // pri 0
        mem.write_u8(n1 + LN_PRI, 5);
        mem.write_u8(n2 + LN_PRI, 10);
        mem.write_u8(n3 + LN_PRI, 5);
        mem.write_u8(n4 + LN_PRI, 0);

        enqueue_impl(&mut mem, list, n1);
        enqueue_impl(&mut mem, list, n2);
        enqueue_impl(&mut mem, list, n3);
        enqueue_impl(&mut mem, list, n4);

        let mut order = Vec::new();
        let mut cur = mem.read_u32(list + LH_HEAD);
        loop {
            let succ = mem.read_u32(cur + LN_SUCC);
            if succ == 0 {
                break;
            }
            order.push(cur);
            cur = succ;
        }
        assert_eq!(order, vec![n2, n1, n3, n4]);
    }

    #[test]
    fn enqueue_with_negative_priority_sorts_after_positive() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        init_list_header(&mut mem, list);
        let pos = 0x200u32;
        let neg = 0x220u32;
        mem.write_u8(pos + LN_PRI, 1);
        mem.write_u8(neg + LN_PRI, (-1i8) as u8);

        enqueue_impl(&mut mem, list, neg);
        enqueue_impl(&mut mem, list, pos);

        assert_eq!(mem.read_u32(list + LH_HEAD), pos);
        assert_eq!(mem.read_u32(pos + LN_SUCC), neg);
    }

    #[test]
    fn find_name_hit_and_miss_case_sensitive() {
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let a = 0x200u32;
        let b = 0x220u32;
        init_list_header(&mut mem, list);

        let name_a = 0x300u32;
        let name_b = 0x310u32;
        write_c_string(&mut mem, name_a, b"Foo");
        write_c_string(&mut mem, name_b, b"bar");
        mem.write_u32(a + LN_NAME, name_a);
        mem.write_u32(b + LN_NAME, name_b);
        add_tail_impl(&mut mem, list, a);
        add_tail_impl(&mut mem, list, b);

        assert_eq!(find_name_impl(&mem, list, b"bar"), b);
        // Case-sensitive: "BAR" must NOT match "bar".
        assert_eq!(find_name_impl(&mem, list, b"BAR"), 0);
        // Not present at all.
        assert_eq!(find_name_impl(&mem, list, b"nope"), 0);
    }

    // --- full guest-program tests via jump-table dispatch ---

    #[test]
    fn add_head_add_tail_remove_via_dispatch() {
        // Build list header + 2 nodes right after the code. AddTail(a),
        // AddTail(b), Remove(a); exit code = list->lh_Head (should be b
        // after a is removed).
        let entry = TRAP_TABLE_END;
        let mut words = Vec::new();
        // A0 = list (patched), A1 = a (patched)
        words.push(move_imm_to_a(0));
        words.push(0);
        words.push(0);
        words.push(move_imm_to_a(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-246)); // AddTail(list, a)

        // A1 = b (patched); A0 still = list
        words.push(move_imm_to_a(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-246)); // AddTail(list, b)

        // A1 = a again, Remove(a)
        words.push(move_imm_to_a(1));
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-252)); // Remove(a)

        // D0 = list->lh_Head (word offset patch not needed -- read via
        // move.l (a0),d0 since A0 still holds list, LH_HEAD offset 0)
        words.push(0x2010); // move.l (a0),d0
        words.push(RTS);

        // Layout right after the code: list header (14 bytes), then node
        // a (14 bytes), then node b (14 bytes).
        let code_len = movea_exec_base_to_a6().len() + words.len();
        let list_addr = entry + (code_len as u32) * 2;
        let a_addr = list_addr + LIST_SIZE;
        let b_addr = a_addr + NODE_SIZE;

        // Patch the immediates: indices are within `words` (offset by 0
        // since movea_exec_base_to_a6 is prepended separately by
        // `program`, but we compute addresses using its length above, so
        // patch indices here are relative to `words` itself, matching
        // where they were pushed).
        words[1] = (list_addr >> 16) as u16;
        words[2] = list_addr as u16;
        words[4] = (a_addr >> 16) as u16;
        words[5] = a_addr as u16;
        words[9] = (b_addr >> 16) as u16;
        words[10] = b_addr as u16;
        words[14] = (a_addr >> 16) as u16;
        words[15] = a_addr as u16;

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        init_list_header(&mut mem, list_addr);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: b_addr + NODE_SIZE,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, b_addr, "b should be the sole remaining head");
    }

    #[test]
    fn create_msg_port_put_get_round_trip_via_dispatch() {
        // CreateMsgPort -> A2 (kept). Build a Message right after the
        // code. PutMsg(port, message); GetMsg(port) -> D0; exit code =
        // D0 (should equal the message's address, and its ln_Type should
        // have become NT_MESSAGE).
        let entry = TRAP_TABLE_END;
        let mut words = Vec::new();
        words.extend_from_slice(&jsr_disp16_a6(-666)); // idx0,1: CreateMsgPort -> D0
        words.push(move_d0_to_a(2)); // idx2: A2 = port
        words.push(move_d0_to_a(0)); // idx3: A0 = port
        words.push(move_imm_to_a(1)); // idx4: A1 = message, patched below
        words.push(0); // idx5: high word
        words.push(0); // idx6: low word
        words.extend_from_slice(&jsr_disp16_a6(-366)); // idx7,8: PutMsg(port, message)
        words.push(0x204A); // idx9: movea.l a2,a0 (a0 = port again)
        words.extend_from_slice(&jsr_disp16_a6(-372)); // idx10,11: GetMsg(port) -> D0
        words.push(RTS); // idx12

        let code_len = movea_exec_base_to_a6().len() + words.len();
        let message_addr = entry + (code_len as u32) * 2;
        words[5] = (message_addr >> 16) as u16;
        words[6] = message_addr as u16;

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);
        // Zero the message header (mn_ReplyPort = 0, mn_Length = 0) --
        // FlatMemory starts zeroed anyway, but be explicit.
        mem.write_u32(message_addr + MN_REPLYPORT, 0);
        mem.write_u16(message_addr + MN_LENGTH, 0);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: message_addr + MESSAGE_HEADER_SIZE,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code as u32, message_addr,
            "GetMsg should return the same message PutMsg queued"
        );
        assert_eq!(
            rt.memory().read_u8(message_addr + LN_TYPE),
            NT_MESSAGE,
            "PutMsg should have set ln_Type to NT_MESSAGE"
        );
    }

    #[test]
    fn create_then_delete_io_request_via_dispatch() {
        // CreateMsgPort -> A2 (kept as the reply port). CreateIORequest
        // (A2, size=24) -> D0 = ioreq; check its header, then
        // DeleteIORequest(ioreq) and DeleteMsgPort(port) should both
        // succeed without error.
        let entry = TRAP_TABLE_END;
        let mut words = Vec::new();
        words.extend_from_slice(&jsr_disp16_a6(-666)); // CreateMsgPort -> D0
        words.push(move_d0_to_a(2)); // A2 = port
        words.push(move_d0_to_a(0)); // A0 = port
        words.push(0x7018); // moveq #24,d0 (size)
        words.extend_from_slice(&jsr_disp16_a6(-654)); // CreateIORequest -> D0
        words.push(0x2600); // move.l d0,d3 (d3 = ioreq, kept across the next calls)
        words.push(0x2043); // movea.l d3,a0 (A0 = ioreq)
        words.extend_from_slice(&jsr_disp16_a6(-660)); // DeleteIORequest(ioreq)
        words.push(0x204A); // movea.l a2,a0 (A0 = port)
        words.extend_from_slice(&jsr_disp16_a6(-672)); // DeleteMsgPort(port)
        words.push(0x2003); // move.l d3,d0 (exit code = ioreq addr)
        words.push(RTS);

        let mut full = movea_exec_base_to_a6().to_vec();
        full.extend_from_slice(&words);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, entry, &full);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + (full.len() as u32) * 2 + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "CreateIORequest should have succeeded");
    }

    #[test]
    fn create_io_request_refuses_a_null_port_or_a_size_under_a_message() {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x3000);
        let before = heap.free_bytes();
        assert!(create_io_request(&mut heap, &mut mem, 0x100, 19).is_none());
        assert!(create_io_request(&mut heap, &mut mem, 0, 32).is_none());
        assert_eq!(heap.free_bytes(), before);
        assert!(create_io_request(&mut heap, &mut mem, 0x100, 20).is_some());
    }

    #[test]
    fn create_io_request_fills_header_and_delete_frees_it() {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x2000);
        let port_addr = 0x1000u32;
        let before_free = heap.total_free();

        let addr = create_io_request(&mut heap, &mut mem, port_addr, 24).unwrap();
        assert_eq!(mem.read_u8(addr + LN_TYPE), NT_MESSAGE);
        assert_eq!(mem.read_u16(addr + MN_LENGTH), 24);
        assert_eq!(mem.read_u32(addr + MN_REPLYPORT), port_addr);
        assert!(heap.total_free() < before_free);

        heap.free(addr).unwrap();
        assert_eq!(heap.total_free(), before_free);
    }

    #[test]
    fn reply_msg_with_reply_port_queues_it_there() {
        let mut mem = FlatMemory::new(0x1000);
        let reply_port = 0x100u32;
        let message = 0x200u32;
        init_list_header(&mut mem, reply_port + MP_MSGLIST);
        mem.write_u32(message + MN_REPLYPORT, reply_port);

        // Direct impl call (mirrors reply_msg_handler's body).
        let rp = mem.read_u32(message + MN_REPLYPORT);
        assert_ne!(rp, 0);
        put_msg_impl(&mut mem, rp, message, NT_REPLYMSG);

        assert_eq!(
            mem.read_u8(message + LN_TYPE),
            NT_REPLYMSG,
            "ReplyMsg should set ln_Type to NT_REPLYMSG"
        );
        assert_eq!(
            rem_head_impl(&mut mem, reply_port + MP_MSGLIST),
            message,
            "the message should now be queued on the reply port"
        );
    }

    #[test]
    fn reply_msg_without_reply_port_only_sets_type() {
        let mut mem = FlatMemory::new(0x1000);
        let message = 0x200u32;
        mem.write_u32(message + MN_REPLYPORT, 0);
        mem.write_u8(message + LN_TYPE, NT_MESSAGE);

        let rp = mem.read_u32(message + MN_REPLYPORT);
        assert_eq!(rp, 0);
        mem.write_u8(message + LN_TYPE, NT_REPLYMSG);

        assert_eq!(mem.read_u8(message + LN_TYPE), NT_REPLYMSG);
    }

    #[test]
    fn get_msg_on_empty_port_returns_null_never_blocks() {
        let mut words = Vec::new();
        words.extend_from_slice(&jsr_disp16_a6(-666)); // CreateMsgPort -> D0
        words.push(move_d0_to_a(0)); // A0 = port
        words.extend_from_slice(&jsr_disp16_a6(-372)); // GetMsg(port) -> D0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("GetMsg on an empty port must return, not block");
        assert_eq!(code, 0, "GetMsg on an empty port should return NULL");
    }

    #[test]
    fn delete_msg_port_null_is_a_no_op() {
        let mut words = Vec::new();
        words.push(move_imm_to_a(0)); // A0 = 0
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-672)); // DeleteMsgPort(NULL)
        words.push(0x7000); // moveq #0,d0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("DeleteMsgPort(NULL) should be a no-op, not an error");
        assert_eq!(code, 0);
    }

    #[test]
    fn create_then_delete_msg_port_round_trip() {
        let mut words = Vec::new();
        words.extend_from_slice(&jsr_disp16_a6(-666)); // CreateMsgPort -> D0
        words.push(move_d0_to_d(2)); // D2 = port (kept for the exit code)
        words.push(move_d0_to_a(0)); // A0 = port
        words.extend_from_slice(&jsr_disp16_a6(-672)); // DeleteMsgPort
        words.push(0x2002); // move.l D2,D0
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "CreateMsgPort should not return NULL");
    }

    #[test]
    fn find_port_of_an_unknown_name_returns_null() {
        let mut words = Vec::new();
        words.push(move_imm_to_a(1)); // A1 = some name pointer (content irrelevant)
        words.push((TRAP_TABLE_END >> 16) as u16);
        words.push(TRAP_TABLE_END as u16);
        words.extend_from_slice(&jsr_disp16_a6(-390)); // FindPort
        words.push(RTS);

        let mut rt = program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    /// A name, a priority and a message list's worth of bytes at `addr`.
    fn make_port(mem: &mut FlatMemory, addr: u32, name_addr: u32, name: &[u8], pri: i8) {
        for (i, &b) in name.iter().chain(&[0u8]).enumerate() {
            mem.write_u8(name_addr + i as u32, b);
        }
        mem.write_u32(addr + LN_NAME, name_addr);
        mem.write_u8(addr + LN_PRI, pri as u8);
    }

    #[test]
    fn add_port_makes_a_port_findable_by_name_in_priority_order() {
        let mut mem = FlatMemory::new(0x2000);
        let list = 0x100;
        init_list_header(&mut mem, list);
        let (low, high, same) = (0x200, 0x300, 0x400);
        make_port(&mut mem, low, 0x500, b"shared", 0);
        make_port(&mut mem, high, 0x520, b"server", 50);
        make_port(&mut mem, same, 0x540, b"shared", 0);
        for port in [low, high, same] {
            add_port_impl(&mut mem, list, port);
        }
        assert_eq!(mem.read_u8(low + LN_TYPE), NT_MSGPORT);
        // The message list is initialized by AddPort: empty, not garbage.
        assert_eq!(
            mem.read_u32(low + MP_MSGLIST + LH_TAILPRED),
            low + MP_MSGLIST
        );
        assert_eq!(find_name_impl(&mem, list, b"server"), high);
        // First of the same name, in list order: enqueued FIFO at one priority.
        assert_eq!(find_name_impl(&mem, list, b"shared"), low);
        assert_eq!(find_name_impl(&mem, list, b"Shared"), 0, "case-sensitive");
        assert_eq!(find_name_impl(&mem, list, b"absent"), 0);
        // Priority order: the 50 comes first.
        assert_eq!(mem.read_u32(list + LH_HEAD), high);
    }

    #[test]
    fn a_second_add_port_changes_nothing() {
        let mut mem = FlatMemory::new(0x2000);
        let list = 0x100;
        init_list_header(&mut mem, list);
        let (a, b) = (0x200, 0x300);
        make_port(&mut mem, a, 0x500, b"a", 0);
        make_port(&mut mem, b, 0x520, b"b", 0);
        add_port_impl(&mut mem, list, a);
        add_port_impl(&mut mem, list, b);
        // Something queued on `a`'s message list must survive a second AddPort.
        let msg = 0x800;
        let head = a + MP_MSGLIST;
        mem.write_u32(head + LH_HEAD, msg);
        mem.write_u32(head + LH_TAILPRED, msg);
        mem.write_u32(msg + LN_SUCC, head + LH_TAIL);
        mem.write_u32(msg + LN_PRED, head);
        add_port_impl(&mut mem, list, a);
        assert_eq!(mem.read_u32(head + LH_HEAD), msg, "queued message kept");
        assert_eq!(find_name_impl(&mem, list, b"a"), a);
        assert_eq!(find_name_impl(&mem, list, b"b"), b);
        assert!(rem_port_impl(&mut mem, list, a));
        assert_eq!(find_name_impl(&mem, list, b"a"), 0, "not linked twice");
        assert_eq!(find_name_impl(&mem, list, b"b"), b);
    }

    #[test]
    fn rem_port_takes_a_port_off_and_ignores_one_that_is_not_on_the_list() {
        let mut mem = FlatMemory::new(0x2000);
        let list = 0x100;
        init_list_header(&mut mem, list);
        let (a, b, stranger) = (0x200, 0x300, 0x400);
        make_port(&mut mem, a, 0x500, b"a", 0);
        make_port(&mut mem, b, 0x520, b"b", 0);
        make_port(&mut mem, stranger, 0x540, b"s", 0);
        add_port_impl(&mut mem, list, a);
        add_port_impl(&mut mem, list, b);
        assert!(!rem_port_impl(&mut mem, list, stranger), "never added");
        assert_eq!(find_name_impl(&mem, list, b"a"), a);
        assert!(rem_port_impl(&mut mem, list, a));
        assert_eq!(find_name_impl(&mem, list, b"a"), 0);
        assert_eq!(find_name_impl(&mem, list, b"b"), b);
        assert!(
            !rem_port_impl(&mut mem, list, a),
            "a second RemPort is harmless"
        );
        assert_eq!(find_name_impl(&mem, list, b"b"), b, "list intact");
    }

    // --- PutMsg/ReplyMsg signalling and WaitPort blocking (issue #359) ---

    const MAIN: u32 = 0x1000;
    const OTHER: u32 = 0x2000;
    const PORT: u32 = 0x3000;

    fn port_mem(task: u32, bit: u8, flags: u8) -> FlatMemory {
        let mut mem = FlatMemory::new(0x8000);
        init_msg_port_fields(&mut mem, PORT, task);
        mem.write_u8(PORT + MP_SIGBIT, bit);
        mem.write_u8(PORT + MP_FLAGS, flags);
        mem
    }

    fn recvd(mem: &FlatMemory, task: u32) -> u32 {
        mem.read_u32(task + crate::exectask::TC_SIGRECVD)
    }

    #[test]
    fn put_msg_signals_the_ports_task_with_its_sigbit_359() {
        let mut mem = port_mem(MAIN, 20, PA_SIGNAL);
        let mut tasks = crate::taskswitch::TaskScheduler::new(MAIN);
        signal_port_task(&mut mem, &mut tasks, PORT);
        assert_eq!(recvd(&mem, MAIN), 1 << 20);
    }

    #[test]
    fn put_msg_to_a_port_owned_by_another_task_sets_that_tasks_bit_359() {
        let mut mem = port_mem(OTHER, 17, PA_SIGNAL);
        let mut tasks = crate::taskswitch::TaskScheduler::new(MAIN);
        tasks.spawn_ready(
            OTHER,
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
        signal_port_task(&mut mem, &mut tasks, PORT);
        assert_eq!(recvd(&mem, OTHER), 1 << 17);
        assert_eq!(recvd(&mem, MAIN), 0, "the sender's own bits are untouched");
    }

    #[test]
    fn a_pa_softint_port_queues_its_interrupt_instead_of_signalling_463() {
        const IS: u32 = 0x5000;
        let mut mem = port_mem(IS, 20, PA_SOFTINT);
        mem.write_u8(IS + 8, 2); // ln_Type = NT_INTERRUPT
        mem.write_u32(IS + 18, 0x6000); // is_Code
        let mut tasks = crate::taskswitch::TaskScheduler::new(MAIN);
        signal_port_task(&mut mem, &mut tasks, PORT);
        assert_eq!(mem.read_u8(IS + 8), 11, "queued: NT_SOFTINT");
        assert!(crate::execint::softints_pending(&tasks.softints));
        assert_eq!(recvd(&mem, MAIN), 0, "no signal");
    }

    #[test]
    fn put_msg_does_not_signal_ignore_softint_placeholder_or_unknown_task_ports_359() {
        for (task, bit, flags) in [
            (MAIN, 20, 2),                         // PA_IGNORE
            (0, 20, 1),                            // PA_SOFTINT with no Interrupt
            (MAIN, MSGPORT_SIGBIT_PLACEHOLDER, 0), // no real bit
            (MAIN, 0xFF, 0),                       // out of range, must not shift-panic
            (0x4000, 20, 0),                       // a task the scheduler doesn't know
            (0, 20, 0),                            // no task at all
        ] {
            let mut mem = port_mem(task, bit, flags);
            let mut tasks = crate::taskswitch::TaskScheduler::new(MAIN);
            signal_port_task(&mut mem, &mut tasks, PORT);
            assert_eq!(
                recvd(&mem, MAIN),
                0,
                "task={task:#x} bit={bit} flags={flags}"
            );
            assert_eq!(
                recvd(&mem, 0x4000),
                0,
                "task={task:#x} bit={bit} flags={flags}"
            );
        }
    }

    #[test]
    fn create_msg_port_reserves_a_real_signal_bit_and_delete_frees_it_359() {
        // AllocSignal(-1) is the highest free bit. CreateMsgPort takes 31,
        // so while the port lives the next AllocSignal gets 30; once
        // DeleteMsgPort has freed it, 31 is the answer again.
        let alloc_any = [0x203C, 0xFFFF, 0xFFFF]; // move.l #-1,d0
        let mut live = Vec::new();
        live.extend_from_slice(&jsr_disp16_a6(-666)); // CreateMsgPort
        live.extend_from_slice(&alloc_any);
        live.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(-1)
        live.push(RTS);
        let mut out = Vec::new();
        assert_eq!(program(&live).run(&mut out, None).unwrap(), 30);

        let mut deleted = Vec::new();
        deleted.extend_from_slice(&jsr_disp16_a6(-666)); // CreateMsgPort
        deleted.push(move_d0_to_a(0));
        deleted.extend_from_slice(&jsr_disp16_a6(-672)); // DeleteMsgPort(a0)
        deleted.extend_from_slice(&alloc_any);
        deleted.extend_from_slice(&jsr_disp16_a6(-330)); // AllocSignal(-1)
        deleted.push(RTS);
        let mut out = Vec::new();
        assert_eq!(program(&deleted).run(&mut out, None).unwrap(), 31);
    }

    #[test]
    fn walks_over_a_cyclic_list_terminate_361() {
        // AddHead of a node already on the list makes its `succ` point at
        // itself; FindName and Enqueue used to spin forever on it.
        let mut mem = FlatMemory::new(0x1000);
        let list = 0x100u32;
        let node = 0x200u32;
        init_list_header(&mut mem, list);
        add_tail_impl(&mut mem, list, node);
        mem.write_u32(node + LN_SUCC, node);
        assert_eq!(find_name_impl(&mem, list, b"nothing"), 0);
        enqueue_impl(&mut mem, list, 0x300);
    }
}
