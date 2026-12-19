//! `bsdsocket.library` maps guest socket calls to host TCP/UDP sockets
//! using `socket2`; it does not provide a guest-side network stack.
//!
//! # Registration and scope
//!
//! The library is registered only when
//! [`crate::dispatch::Runtime::enable_bsdsocket`] is enabled, keeping
//! host network access opt-in. Implemented calls cover IPv4 TCP/UDP,
//! socket options, `WaitSelect`, socket events, DNS, service/protocol
//! lookups, the address conversions (`inet_aton`, `inet_pton`,
//! `inet_ntop`, which also convert IPv6 addresses), and `getaddrinfo`,
//! `freeaddrinfo`, `gai_strerror` and `getnameinfo`, which answer IPv4
//! addresses only. `ObtainSocket` and its release variants return
//! `EOPNOTSUPP`; network database lookups return `NULL`, and
//! `getservent()` and `getprotoent()` step through the host's `services` and
//! `protocols` files ([`crate::netdb`]). Other unimplemented LVOs remain
//! unknown calls.
//!
//! The newer calls behave as AmiNetXDuo's `bsdsocket.library` does in a
//! build without IPv6, down to its parsers, error codes and messages.
//!
//! With [`NetAccess::Loopback`], the sockets reach only the host's
//! loopback interface, and name lookups use no name server: the library
//! behaves like a stack with only its loopback interface.
//!
//! # Socket behavior
//!
//! Sockets are blocking by default. `IoctlSocket(FIONBIO)` opts into
//! non-blocking mode. `WaitSelect` uses `poll(2)` on Unix and returns
//! `EOPNOTSUPP` elsewhere. It looks without blocking, and when nothing is
//! ready waits a slice (10 ms, 50 ms for a lone task): with other tasks
//! about, it parks the task ([`crate::taskswitch::TaskState::BlockedOnSelect`],
//! woken by a signal in its mask or by the slice's timer) and the call is
//! re-trapped, so the others run (issue #651; it used to poll inside the
//! handler, which starved every other task); with none able to run it waits
//! on the descriptors for the rest of the slice. The timeout is kept across
//! the re-traps ([`BsdSocketState::select_deadlines`]).
//!
//! `SO_EVENTMASK` arms per-socket `FD_*` events, and
//! `GetSocketEvents` drains detected events. Event-armed sockets are
//! polled alongside the caller's `WaitSelect` descriptors. `FD_CONNECT`
//! detection is omitted.
//!
//! # Errors and lookups
//!
//! `Errno()` uses fixed BSD error numbers translated from common
//! `std::io::ErrorKind` values, rather than host-specific errno values.
//! DNS and service/protocol lookups use host facilities and return IPv4
//! addresses only. Lookup failures use the library `Errno()` channel.
//! Guest `hostent` data remains valid until the next lookup, matching the
//! reusable result buffer behavior. `gethostbyname_r` and `gethostbyaddr_r`
//! fill a `hostent` and buffer the caller supplies instead.
//!
//! `connect` and `accept` outcomes populate `call_detail` for
//! `--snoop`; routine `EAGAIN` results from accept polling are omitted.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, ToSocketAddrs};

use socket2::{Domain, SockAddr, Socket, Type};

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext, LibraryTable};
use crate::exectask;
use crate::lvos::bsdsocket::BSDSOCKET_LVOS;
use crate::memory::AddressSpace;

// --- Fixed BSD errno numbering (bsdsocket.library's own, not the host's) ---

pub const EINTR: i32 = 4;
pub const EBADF: i32 = 9;
pub const EACCES: i32 = 13;
pub const EFAULT: i32 = 14;
pub const EINVAL: i32 = 22;
/// `EMSGSIZE` (BSD value 40): a message too large to send.
pub const EMSGSIZE: i32 = 40;
pub const EMFILE: i32 = 24;
pub const ENOSPC: i32 = 28;
pub const EAGAIN: i32 = 35;
pub const EINPROGRESS: i32 = 36;
pub const EALREADY: i32 = 37;
pub const ENOTSOCK: i32 = 38;
pub const EOPNOTSUPP: i32 = 45;
pub const EAFNOSUPPORT: i32 = 47;
pub const EADDRINUSE: i32 = 48;
pub const EADDRNOTAVAIL: i32 = 49;
pub const ENETUNREACH: i32 = 51;
pub const ECONNABORTED: i32 = 53;
pub const ECONNRESET: i32 = 54;
pub const ENOTCONN: i32 = 57;
pub const ETIMEDOUT: i32 = 60;
pub const ECONNREFUSED: i32 = 61;
pub const EIO_: i32 = 5;

// --- <netdb.h>'s h_errno codes -- see the module docs' "DNS" section
// for why these travel through the same Errno()/SetErrnoPtr() channel
// as ordinary errno values instead of a separate mechanism.
pub const HOST_NOT_FOUND: i32 = 1;
pub const TRY_AGAIN: i32 = 2;
pub const NO_RECOVERY: i32 = 3;
/// What `gethostbyname_r()` and `gethostbyaddr_r()` leave in `*he` when the
/// call failed for a reason that isn't the lookup's: a `NULL` or too small
/// buffer, with `Errno()` saying which.
pub const NETDB_INTERNAL: i32 = -1;
const NETDB_SUCCESS: i32 = 0;
/// `ERANGE` (BSD value 34): the buffer given to `gethostbyname_r()` or
/// `gethostbyaddr_r()` is too small for the answer.
pub const ERANGE: i32 = 34;
/// `ENXIO` (BSD value 6): `QueryInterfaceTagList()` was given a name that is no
/// interface.
pub const ENXIO: i32 = 6;
/// `ENOBUFS` (BSD value 55): no memory for the answer.
pub const ENOBUFS: i32 = 55;

// --- <libraries/bsdsocket.h>'s interface query tags (the Roadshow SDK, NDK
// 3.2), the ones `QueryInterfaceTagList()` answers here, and the values it
// answers with. Checked against the SDK's `netinclude/libraries/bsdsocket.h`
// (`IFQ_BASE` TAG_USER+1900 and each tag's offset, `SM_Up` 3, `IFABT_Unknown`
// 0, `IFABT_Static` 1), its `include/devices/sana2.h` (`S2WireType_Ethernet`
// 1) and its `sfd/bsdsocket_lib.sfd` (the registers of the three calls).
const IFQ_BASE: u32 = TAG_USER + 1900;
const IFQ_HARDWARE_ADDRESS_SIZE: u32 = IFQ_BASE + 3;
const IFQ_HARDWARE_ADDRESS: u32 = IFQ_BASE + 4;
const IFQ_MTU: u32 = IFQ_BASE + 5;
const IFQ_HARDWARE_TYPE: u32 = IFQ_BASE + 7;
const IFQ_ADDRESS: u32 = IFQ_BASE + 14;
const IFQ_DESTINATION_ADDRESS: u32 = IFQ_BASE + 15;
const IFQ_BROADCAST_ADDRESS: u32 = IFQ_BASE + 16;
const IFQ_NETMASK: u32 = IFQ_BASE + 17;
const IFQ_METRIC: u32 = IFQ_BASE + 18;
const IFQ_STATE: u32 = IFQ_BASE + 19;
const IFQ_ADDRESS_BIND_TYPE: u32 = IFQ_BASE + 20;
const IFQ_PRIMARY_DNS_ADDRESS: u32 = IFQ_BASE + 22;
const IFQ_SECONDARY_DNS_ADDRESS: u32 = IFQ_BASE + 23;
const IFQ_GET_DEBUG_MODE: u32 = IFQ_BASE + 30;
const IFQ_HARDWARE_MTU: u32 = IFQ_BASE + 34;
/// `SM_Up`: the interface is ready to receive and transmit.
const SM_UP: u32 = 3;
/// `IFABT_Unknown` and `IFABT_Static`, for `IFQ_AddressBindType`.
const IFABT_UNKNOWN: u32 = 0;
const IFABT_STATIC: u32 = 1;
/// `S2WireType_Ethernet`, the SANA-II hardware type of an interface that has
/// an Ethernet address.
const S2WIRETYPE_ETHERNET: u32 = 1;

// --- <netdb.h>'s getaddrinfo()/getnameinfo() error codes, their return
// values rather than an Errno() code.
pub const EAI_BADFLAGS: i32 = -1;
pub const EAI_NONAME: i32 = -2;
pub const EAI_AGAIN: i32 = -3;
pub const EAI_FAIL: i32 = -4;
pub const EAI_NODATA: i32 = -5;
pub const EAI_FAMILY: i32 = -6;
pub const EAI_SOCKTYPE: i32 = -7;
pub const EAI_SERVICE: i32 = -8;
pub const EAI_ADDRFAMILY: i32 = -9;
pub const EAI_MEMORY: i32 = -10;
pub const EAI_SYSTEM: i32 = -11;
pub const EAI_BADHINTS: i32 = -12;
pub const EAI_PROTOCOL: i32 = -13;

// --- getaddrinfo()'s ai_flags: <netdb.h>, plus AmiNetXDuo's
// AI_ADDRCONFIG (<aminetxduo/addrinfo.h>).
const AI_PASSIVE: i32 = 1;
const AI_CANONNAME: i32 = 2;
const AI_NUMERICHOST: i32 = 4;
const AI_EXT: i32 = 8;
const AI_NUMERICSERV: i32 = 16;
const AI_ADDRCONFIG: i32 = 0x400;

// --- getnameinfo()'s flags: <netdb.h>.
const NI_NUMERICHOST: u32 = 1;
const NI_NUMERICSERV: u32 = 2;
const NI_NOFQDN: u32 = 4;
const NI_NAMEREQD: u32 = 8;
const NI_DGRAM: u32 = 16;
const NI_WITHSCOPEID: u32 = 32;

/// `FIONBIO` -- `_IOW('f', 126, LONG)` per a real Roadshow
/// `<sys/filio.h>`/`<sys/ioccom.h>` (re-derived: `IOC_IN (0x80000000) |
/// (sizeof(LONG)=4 << 16) | ('f'=0x66 << 8) | 126`), the one
/// `IoctlSocket` command this backend implements -- see
/// [`ioctl_socket_handler`].
const FIONBIO: u32 = 0x8004_667E;

/// `FIONREAD` -- `_IOR('f', 127, LONG)` (`IOC_OUT (0x40000000) |
/// (sizeof(LONG)=4 << 16) | ('f'=0x66 << 8) | 127`), the other real
/// `IoctlSocket` command this backend implements -- "how many bytes are
/// available to read right now" -- see [`ioctl_socket_handler`]. Only
/// read from [`ioctl_socket_handler`]'s `#[cfg(unix)]` half (issue
/// #61), hence the `allow` on non-Unix targets.
#[cfg_attr(not(unix), allow(dead_code))]
const FIONREAD: u32 = 0x4004_667F;

/// `MSG_PEEK` -- a real `<sys/socket.h>` (Roadshow) value, not
/// invented. The only `recv`/`recvfrom` flag this backend interprets
/// (see [`recv_handler`]) -- every other `MSG_*` flag is accepted but
/// silently ignored.
const MSG_PEEK: i32 = 0x2;

// --- SocketBaseTagList tag encoding -- a real `<libraries/bsdsocket.h>`
// (Roadshow) / `<utility/tagitem.h>` (`TAG_USER`), not invented. See
// [`socket_base_tag_list_handler`]'s doc for the bit layout these
// combine into.
const TAG_DONE: u32 = 0;
const TAG_IGNORE: u32 = 1;
const TAG_MORE: u32 = 2;
const TAG_SKIP: u32 = 3;
const TAG_USER: u32 = 0x8000_0000;
const SBTF_REF: u32 = 0x8000;
const SBTF_SET: u32 = 1;
const SBTC_BREAKMASK: u32 = 1;
const SBTC_SIGEVENTMASK: u32 = 4;
const SBTC_DTABLESIZE: u32 = 8;
const SBTC_ERRNOLONGPTR: u32 = 24;
const SBTC_HERRNOLONGPTR: u32 = 25;
const SBTC_RELEASESTRPTR: u32 = 29;

/// The `SBTC_HAVE_*` tags, which ask whether an API is there (the numbers are
/// those of the Roadshow SDK's `netinclude/libraries/bsdsocket.h`, NDK 3.2,
/// checked against it), and what this library answers: `true`
/// only when every call the API covers is implemented, so that a program that
/// probes first neither skips what is here nor calls what isn't. The
/// calls are listed in the autodoc of each, under "NOTES".
///
/// - `SBTC_HAVE_LOCAL_DATABASE_API`: `getservent()`, `getprotoent()`,
///   `getnetent()` and their `set` and `end` calls.
/// - `SBTC_HAVE_GETHOSTADDR_R_API`: `gethostbyname_r()`, `gethostbyaddr_r()`.
/// - `SBTC_HAVE_ADDRESS_CONVERSION_API`: `inet_aton()`, `inet_pton()`,
///   `inet_ntop()`, `In_LocalAddr()` and `In_CanForward()`.
/// - `SBTC_HAVE_INTERFACE_API`: `ObtainInterfaceList()`,
///   `ReleaseInterfaceList()` and `QueryInterfaceTagList()`, which the
///   autodoc ties to this tag. The calls that change interfaces
///   (`AddInterfaceTagList()`, `ConfigureInterfaceTagList()`,
///   `RemoveInterface()`) are not implemented, and stop the run if called.
///
/// Not yet: the DNS API, and the rest, which this library does not have at
/// all.
const SBTC_HAVE_TAGS: [(u32, bool); 11] = [
    (41, false), // SBTC_HAVE_ROUTING_API
    (47, true),  // SBTC_HAVE_INTERFACE_API
    (50, false), // SBTC_HAVE_MONITORING_API
    (53, false), // SBTC_HAVE_STATUS_API
    (54, false), // SBTC_HAVE_DNS_API
    (59, true),  // SBTC_HAVE_LOCAL_DATABASE_API
    (60, true),  // SBTC_HAVE_ADDRESS_CONVERSION_API
    (61, false), // SBTC_HAVE_KERNEL_MEMORY_API
    (63, false), // SBTC_HAVE_SERVER_API
    (67, false), // SBTC_HAVE_ROADSHOWDATA_API
    (69, true),  // SBTC_HAVE_GETHOSTADDR_R_API
];

// --- GetSocketEvents()/SO_EVENTMASK event bits -- a real
// <libraries/bsdsocket.h> (Roadshow) value set, not invented. See
// [`wait_select_poll`]'s event-synthesis pass and
// [`get_socket_events_handler`].
// Only read from `wait_select_poll`'s `#[cfg(unix)]` half (issue #61
// again: these are real `<libraries/bsdsocket.h>` values, used for
// real event synthesis, but only on the platform that actually
// implements it), hence the `allow` on non-Unix targets.
#[cfg_attr(not(unix), allow(dead_code))]
const FD_ACCEPT: u32 = 0x01;
#[cfg_attr(not(unix), allow(dead_code))]
const FD_CONNECT: u32 = 0x02;
#[allow(dead_code)] // listed for completeness against the real header; no
// portable way to detect true OOB-data-pending short of a peek this
// backend doesn't yet perform for FD_OOB specifically (see the module
// docs -- FD_OOB/MSG_OOB share the same unimplemented-OOB gap as
// WaitSelect's own exceptfds).
const FD_OOB: u32 = 0x04;
#[cfg_attr(not(unix), allow(dead_code))]
const FD_READ: u32 = 0x08;
#[cfg_attr(not(unix), allow(dead_code))]
const FD_WRITE: u32 = 0x10;
#[cfg_attr(not(unix), allow(dead_code))]
const FD_ERROR: u32 = 0x20;
#[cfg_attr(not(unix), allow(dead_code))]
const FD_CLOSE: u32 = 0x40;

/// `SO_EVENTMASK` -- a real `<sys/socket.h>` (Roadshow) value, not
/// invented. Purely internal bookkeeping (which `FD_*` bits arm an event
/// on this socket) -- unlike every other `setsockopt`/`getsockopt`
/// option this module implements, it has no underlying real host socket
/// option to translate to/from, so [`setsockopt_handler`]/
/// [`getsockopt_handler`] special-case it before ever reaching their
/// normal `socket2`-backed dispatch.
const SO_EVENTMASK: i32 = 0x2001;

/// Maps a [`std::io::Error`] from a `socket2` call to the fixed BSD
/// `errno` numbering `bsdsocket.library` documents -- see the module
/// docs' "Errno" section for why this doesn't inspect the host's raw OS
/// errno.
fn translate_errno(e: &std::io::Error) -> i32 {
    use std::io::ErrorKind::*;
    // NOT is_connect_in_progress(e) here: that check treats any
    // WouldBlock-kind error as "connect still in progress" (a heuristic
    // only valid for connect() itself, whose non-blocking "not done yet"
    // signal can surface as either ErrorKind -- see that function's own
    // doc), but accept()/send()/recv()'s own genuine EAGAIN/EWOULDBLOCK
    // is *also* WouldBlock-kind. Calling it here made every one of
    // those wrongly report EINPROGRESS instead of EAGAIN -- a real
    // regression this module briefly shipped, caught by a real
    // conformance suite (bsdsocktest's "accept(): EWOULDBLOCK when
    // non-blocking, no pending" test) rather than by this module's own
    // (all-synthetic, until then) test coverage. connect_handler already
    // checks is_connect_in_progress itself, in its own dedicated match
    // arm, before ever falling through to this function -- it doesn't
    // need this function to also know about it.
    match e.kind() {
        WouldBlock => EAGAIN,
        Interrupted => EINTR,
        ConnectionRefused => ECONNREFUSED,
        ConnectionReset | ConnectionAborted => ECONNRESET,
        NotConnected => ENOTCONN,
        TimedOut => ETIMEDOUT,
        AddrInUse => EADDRINUSE,
        PermissionDenied => EACCES,
        InvalidInput => EINVAL,
        _ => EIO_,
    }
}

/// Domain/type constants `socket()` accepts -- `<sys/socket.h>`'s real
/// values, and the only ones this backend supports (AF_INET/SOCK_STREAM/
/// SOCK_DGRAM), matching Copperline's own host-socket backend's Phase 1
/// scope.
const AF_INET: i32 = 2;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;

/// Families only the address conversions and `getaddrinfo()`'s hints
/// see: `AF_INET6` is 28 in AmiNetXDuo and AROS, and 23 in the NDK headers
/// the toolchain uses. AmiNetXDuo takes both as `AF_INET6`
/// (`bsd_af_in()`), and so does this library.
const AF_UNSPEC: i32 = 0;
const AF_INET6: i32 = 28;
const AF_INET6_23: i32 = 23;

// --- setsockopt/getsockopt levels and option names -- real
// <sys/socket.h>/<netinet/tcp.h> values from a real Roadshow NDK, not
// invented. See [`setsockopt_handler`]/[`getsockopt_handler`].
const SOL_SOCKET: i32 = 0xFFFF;
const IPPROTO_TCP: i32 = 6;
const IPPROTO_UDP: i32 = 17;
const SO_REUSEADDR: i32 = 0x0004;
const SO_KEEPALIVE: i32 = 0x0008;
const SO_LINGER: i32 = 0x0080;
const SO_SNDBUF: i32 = 0x1001;
const SO_RCVBUF: i32 = 0x1002;
const SO_SNDTIMEO: i32 = 0x1005;
const SO_RCVTIMEO: i32 = 0x1006;
const SO_ERROR: i32 = 0x1007;
const SO_TYPE: i32 = 0x1008;
const TCP_NODELAY: i32 = 0x01;

/// A cap on concurrently open sockets -- a plain sanity bound against
/// runaway guest socket creation, same reasoning (and the same value) as
/// Copperline's own `MAX_OPEN_HOST_SOCKETS`.
const MAX_OPEN_SOCKETS: usize = 64;

/// One open socket: the real host `Socket` plus enough bookkeeping to
/// answer `getsockname`/`getpeername`/`accept` without extra host calls
/// where `socket2` doesn't already provide them cheaply.
struct SocketEntry {
    socket: Socket,
    /// `SO_EVENTMASK`'s armed `FD_*` bits (see [`wait_select_poll`]'s
    /// event-synthesis pass) -- `0` (the default) means "no events
    /// armed", matching every socket's real default.
    event_mask: u32,
    /// `FD_*` bits [`wait_select_poll`] has detected as real and not yet
    /// handed back by [`get_socket_events_handler`] -- the queue that
    /// function drains.
    pending_events: u32,
    /// Whether `listen()` was ever called on this socket -- distinguishes
    /// "readable" (`FD_READ`, real data) from "a connection is waiting"
    /// (`FD_ACCEPT`) when interpreting a `POLLIN` result, since both look
    /// identical at the `poll(2)` level.
    is_listener: bool,
    /// Whether a connection was ever established on this socket
    /// (`connect()` succeeded or began in-progress, or the socket came
    /// from `accept()`). Gates [`wait_select_poll`]'s connection-
    /// lifecycle event classification (`FD_WRITE`, `POLLHUP`-derived
    /// `FD_CLOSE`): Linux's `poll(2)` reports a never-connected TCP
    /// socket as `POLLOUT|POLLHUP` where BSD/macOS reports nothing, and
    /// the real Amiga bsdsocket stack is BSD-derived -- treating those
    /// as events would fire `FD_WRITE` spuriously on sockets no
    /// connection ever touched (caught by CI's Linux runners on a test
    /// that passed on macOS).
    connected: bool,
}

impl SocketEntry {
    fn new(socket: Socket) -> Self {
        SocketEntry {
            socket,
            event_mask: 0,
            pending_events: 0,
            is_listener: false,
            connected: false,
        }
    }
}

/// What the guest's sockets reach -- see
/// [`crate::dispatch::Runtime::enable_bsdsocket`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetAccess {
    /// The host's network, as any host program reaches it.
    #[default]
    Host,
    /// Only the host's loopback interface: the guest behaves like a TCP/IP
    /// stack with no network interface but its loopback, as AmiNetXDuo
    /// does before an interface is added. Binding to `INADDR_ANY` binds to
    /// `127.0.0.1`, and so do `listen()` and `sendto()` on a socket with no
    /// address yet; another address that isn't on 127.0.0.0/8 fails with
    /// `EADDRNOTAVAIL`, and so does a destination with `ENETUNREACH`. Names
    /// resolve from a host table that has only `localhost` and `loopback`,
    /// with no name server to ask.
    Loopback,
}

/// Host-side `bsdsocket.library` state: the open-socket handle table and
/// the `Errno()`/`SetErrnoPtr()` bookkeeping every call updates. Lives on
/// [`crate::dispatch::Runtime`] as its own top-level field (like
/// [`crate::dosfile::DosState`]), not nested under `DosState` -- no
/// natural coupling to `dos.library`'s own state.
pub struct BsdSocketState {
    sockets: HashMap<i32, SocketEntry>,
    /// When each task's `WaitSelect` that is waiting for something gives up,
    /// on the run's clock: the call is re-trapped from scratch each time the
    /// task wakes (issue #651), so its timeout has to be remembered. Removed
    /// when the call finishes.
    select_deadlines: HashMap<u32, std::time::Instant>,
    /// The last error code any handler here set -- what `Errno()`
    /// returns.
    last_errno: i32,
    /// Guest address `SetErrnoPtr` asked to also mirror `last_errno`
    /// into on every update (real `bsdsocket.library`'s way of keeping a
    /// C runtime's global `errno` variable in sync without a per-call
    /// round trip) -- `None` until a guest calls `SetErrnoPtr`. See
    /// [`Self::errno_ptr_size`] for the variable's real size, and
    /// [`Self::set_errno`] for how that size is honored.
    errno_ptr: Option<u32>,
    /// The size, in bytes, of the variable [`Self::errno_ptr`] points
    /// at -- `1` (`BYTE`), `2` (`WORD`), or `4` (`LONG`, the default).
    /// Real `SetErrnoPtr`'s own second argument (`SocketBaseTagList`'s
    /// `SBTC_ERRNOLONGPTR` tag always implies `4`, matching its own
    /// name). Only the low `errno_ptr_size` bytes of the guest variable
    /// are written -- confirmed against `bsdsocktest`'s own
    /// `SetErrnoPtr(): 1-byte variable`/`2-byte variable` tests, which
    /// register a real `BYTE`/`WORD` C local and only check it becomes
    /// non-zero (not an exact value), so this doesn't need to reproduce
    /// any particular truncation/sign-extension convention beyond
    /// "the low N bytes of the real error code, big-endian, like every
    /// other multi-byte value this runtime writes to guest memory."
    errno_ptr_size: u8,
    /// Guest address [`SocketBaseTagList`]'s `SBTC_HERRNOLONGPTR` tag (or
    /// [`set_herrno_ptr_handler`]-equivalent) asked to mirror `h_errno`
    /// into -- the *separate* variable real `gethostbyname`/
    /// `gethostbyaddr` failures report through (see the module docs'
    /// "DNS" section: this runtime originally, wrongly, folded DNS
    /// failures into the same channel as [`Self::errno_ptr`]; real
    /// `bsdsocket.library` keeps them distinct, confirmed against a real
    /// conformance suite -- `bsdsocktest`'s own `testutil.c` registers
    /// both pointers separately and reads them back independently).
    /// `None` until a guest registers one.
    ///
    /// [`SocketBaseTagList`]: socket_base_tag_list_handler
    herrno_ptr: Option<u32>,
    /// Guest heap address of a small scratch buffer [`inet_ntoa_handler`]
    /// reuses across calls for its dotted-decimal string result
    /// (matching real `Inet_NtoA`'s own "static buffer, valid until the
    /// next call" contract) -- allocated lazily on first use.
    ntoa_buf: Option<u32>,
    /// Every guest-heap allocation [`build_hostent`] built for the
    /// *previous* successful [`gethostbyname_handler`] or
    /// [`gethostbyaddr_handler`] call (whichever ran last -- both share
    /// this one slot, matching real `bsdsocket.library`'s own single
    /// static result buffer) -- the `struct hostent`, the name copy, the
    /// aliases array, the address-pointer array, and each address block
    /// -- freed at the start of the next call rather than ever being
    /// freed by the guest (see the module docs' "DNS" section for why).
    /// Empty until the first successful lookup.
    hostent_allocs: Vec<u32>,
    /// Same lifetime pattern as [`Self::hostent_allocs`], but for
    /// [`getservbyname_handler`]/[`getservbyport_handler`]'s `struct
    /// servent*` result -- a separate static buffer from `hostent`,
    /// matching real `bsdsocket.library`'s own per-function-family
    /// static results. Only read from [`build_servent`]'s
    /// `#[cfg(unix)]` body (issue #61), hence the `allow` on non-Unix
    /// targets.
    #[cfg_attr(not(unix), allow(dead_code))]
    servent_allocs: Vec<u32>,
    /// Same lifetime pattern as [`Self::hostent_allocs`], but for
    /// [`getprotobyname_handler`]/[`getprotobynumber_handler`]'s
    /// `struct protoent*` result. Only read from [`build_protoent`]'s
    /// `#[cfg(unix)]` body (issue #61), hence the `allow` on non-Unix
    /// targets.
    #[cfg_attr(not(unix), allow(dead_code))]
    protoent_allocs: Vec<u32>,
    /// The host's `services` database and the next entry `getservent()`
    /// returns: read when the first is asked for, and dropped, with the
    /// position, by `endservent()` (`setservent()` only rewinds). See
    /// [`crate::netdb`].
    services: Option<Vec<crate::netdb::ServiceEntry>>,
    service_cursor: usize,
    /// As [`Self::services`], for `getprotoent()`.
    protocols: Option<Vec<crate::netdb::ProtocolEntry>>,
    protocol_cursor: usize,
    /// Guest heap address of a small, lazily-allocated buffer holding
    /// this library's version/release identifier string, returned by
    /// `SocketBaseTagList`'s `SBTC_RELEASESTRPTR` query -- see
    /// [`socket_base_tag_list_handler`].
    release_str_buf: Option<u32>,
    /// The last `h_errno`-shaped code any DNS handler here recorded --
    /// mirrors [`Self::last_errno`]'s own role, but for the separate
    /// `h_errno` channel, used as the initial value a lazily-allocated
    /// [`Self::herrno_ptr`] starts with (see
    /// [`socket_base_tag_list_handler`]'s `SBTC_HERRNOLONGPTR` GET
    /// branch).
    last_herrno: i32,
    /// `SBTC_SIGEVENTMASK`'s current value: the Exec signal bit(s)
    /// [`wait_select_poll`]'s event-synthesis pass raises when it detects
    /// a real, armed `SO_EVENTMASK` event on any socket. `0` (the
    /// default) means no signal is armed for events at all.
    sigeventmask: u32,
    /// `SBTC_BREAKMASK`'s current value -- plain round-trip storage (no
    /// handler here currently *acts* on it; nothing in this backend
    /// synthesizes its own Ctrl-C delivery independent of the guest's own
    /// task signal state). Defaults to `SIGBREAKF_CTRL_C` (bit 12),
    /// matching real `bsdsocket.library`'s own default.
    breakmask: u32,
    /// `SBTC_DTABLESIZE`'s current value -- what [`getdtablesize_handler`]
    /// returns and [`socket_handler`]'s own `MAX_OPEN_SOCKETS`-shaped
    /// admission check now consults instead of the fixed constant, so a
    /// guest that raises it via `SocketBaseTagList` really can open more
    /// sockets afterward. Starts at [`MAX_OPEN_SOCKETS`]; capped growth
    /// (see [`socket_base_tag_list_handler`]'s `SBTC_DTABLESIZE` SET
    /// branch) against unbounded guest-driven allocation.
    dtablesize: u32,
    /// [`get_socket_events_handler`]'s round-robin cursor: the last fd
    /// handed back, so consecutive calls with multiple sockets pending
    /// visit them in rotation rather than always returning the
    /// lowest-numbered one (real documented `GetSocketEvents` behavior --
    /// confirmed against `bsdsocktest`'s own round-robin test). `-1`
    /// (never yet returned anything) sorts before every real fd.
    event_cursor: i32,
    /// What the guest's sockets reach: set by
    /// [`crate::dispatch::Runtime::enable_bsdsocket`].
    access: NetAccess,
    /// The `struct addrinfo` nodes [`getaddrinfo_handler`] handed out and
    /// [`freeaddrinfo_handler`] hasn't freed yet. Each node is one guest
    /// allocation holding the `struct addrinfo`, its `sockaddr_in` and its
    /// canonical name, so a caller may free a list or any tail of it.
    addrinfo_nodes: HashSet<u32>,
    /// The `struct List`s [`obtain_interface_list_handler`] handed out and
    /// [`release_interface_list_handler`] hasn't freed yet: each is one
    /// guest allocation holding the list, its nodes and their names.
    interface_lists: HashSet<u32>,
    /// Guest heap address of the `gai_strerror()` messages, allocated on
    /// first use and kept for the library's lifetime.
    gai_messages: Option<u32>,
}

/// `SIGBREAKF_CTRL_C` (bit 12) -- `exec/exec.h`'s standard Ctrl-C signal
/// bit, and real `bsdsocket.library`'s own default `SBTC_BREAKMASK`.
const SIGBREAKF_CTRL_C: u32 = 1 << 12;

impl BsdSocketState {
    /// The lowest unused descriptor number (from 0), like BSD's lowest
    /// free fd. The Roadshow autodoc for `getdtablesize()` has the
    /// descriptor table "numbered with small integers starting at 0", and
    /// AmiNetXDuo's `bsd_fd_alloc()` hands out the lowest free slot from 0
    /// too: a program such as `bebbosshd`, whose listening socket is the
    /// first, passes `nfds` 1 to `WaitSelect()` and would never see a socket
    /// numbered 1. Numbers are reused after `CloseSocket`, so they stay
    /// small instead of counting up for the life of the process.
    ///
    /// `None` when every number below [`Self::fd_limit`] is taken.
    fn lowest_free_fd(&self) -> Option<i32> {
        (0..self.fd_limit() as i32).find(|fd| !self.sockets.contains_key(fd))
    }

    /// One past the highest descriptor number this runtime hands out:
    /// the descriptor table size, but never beyond what a guest
    /// `fd_set` (256 bits) can name -- a higher fd could never be
    /// reported by `WaitSelect`.
    fn fd_limit(&self) -> u32 {
        self.dtablesize.min(FD_SET_BYTES * 8)
    }

    /// Forgets a task that has gone: the timeout of a `WaitSelect` it was
    /// parked in must not become a new task's at the same address.
    pub(crate) fn forget_task(&mut self, task: u32) {
        self.select_deadlines.remove(&task);
    }

    pub fn new() -> Self {
        Self {
            sockets: HashMap::new(),
            select_deadlines: HashMap::new(),
            last_errno: 0,
            errno_ptr: None,
            errno_ptr_size: 4,
            herrno_ptr: None,
            ntoa_buf: None,
            hostent_allocs: Vec::new(),
            servent_allocs: Vec::new(),
            protoent_allocs: Vec::new(),
            services: None,
            service_cursor: 0,
            protocols: None,
            protocol_cursor: 0,
            release_str_buf: None,
            last_herrno: 0,
            sigeventmask: 0,
            breakmask: SIGBREAKF_CTRL_C,
            dtablesize: MAX_OPEN_SOCKETS as u32,
            event_cursor: -1,
            access: NetAccess::Host,
            addrinfo_nodes: HashSet::new(),
            interface_lists: HashSet::new(),
            gai_messages: None,
        }
    }

    pub fn set_access(&mut self, access: NetAccess) {
        self.access = access;
    }

    /// The address a `bind()` to `sa` binds the host socket to: `sa`
    /// itself, or with [`NetAccess::Loopback`], `127.0.0.1` for
    /// `INADDR_ANY`, and `EADDRNOTAVAIL` for an address off 127.0.0.0/8,
    /// which a stack with only its loopback interface doesn't have.
    fn bind_address(&self, sa: SocketAddrV4) -> Result<SocketAddrV4, i32> {
        match self.access {
            NetAccess::Host => Ok(sa),
            NetAccess::Loopback if sa.ip().is_unspecified() => {
                Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, sa.port()))
            }
            NetAccess::Loopback if sa.ip().is_loopback() => Ok(sa),
            NetAccess::Loopback => Err(EADDRNOTAVAIL),
        }
    }

    /// The destination a `connect()` or `sendto()` to `sa` reaches: `sa`
    /// itself, or with [`NetAccess::Loopback`], `ENETUNREACH` for an
    /// address off 127.0.0.0/8, which a stack with only its loopback
    /// interface has no route to. `INADDR_ANY` is this host, as in BSD.
    fn destination(&self, sa: SocketAddrV4) -> Result<SocketAddrV4, i32> {
        match self.access {
            NetAccess::Host => Ok(sa),
            NetAccess::Loopback if sa.ip().is_unspecified() => {
                Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, sa.port()))
            }
            NetAccess::Loopback if sa.ip().is_loopback() => Ok(sa),
            NetAccess::Loopback => Err(ENETUNREACH),
        }
    }

    /// Records `code` as the current `Errno()` value, and mirrors it into
    /// guest memory at [`Self::errno_ptr`] if one was set via
    /// `SetErrnoPtr`/`SocketBaseTagList(SBTC_ERRNOLONGPTR)`. Called by
    /// every fallible handler on both success (`code = 0`) and failure,
    /// matching real `bsdsocket.library`'s own "every call sets errno,
    /// not just failing ones" behavior. Does *not* touch
    /// [`Self::herrno_ptr`] -- see [`Self::set_herrno`].
    fn set_errno(&mut self, mem: &mut dyn AddressSpace, code: i32) {
        self.last_errno = code;
        if let Some(ptr) = self.errno_ptr {
            match self.errno_ptr_size {
                1 => mem.write_u8(ptr, code as u8),
                2 => mem.write_u16(ptr, code as u16),
                _ => mem.write_u32(ptr, code as u32),
            }
        }
    }

    /// Mirrors `code` into guest memory at [`Self::herrno_ptr`] if one
    /// was registered via `SocketBaseTagList(SBTC_HERRNOLONGPTR)` -- the
    /// separate `h_errno` channel real `gethostbyname`/`gethostbyaddr`
    /// failures report through, distinct from [`Self::set_errno`] (see
    /// the module docs' "DNS" section). A no-op if no pointer was ever
    /// registered -- unlike `errno`, real `h_errno` has no host-visible
    /// "current value" this runtime tracks independently of a caller's
    /// own registered mirror, since nothing here reads it back the way
    /// `Errno()` does for plain errno.
    fn set_herrno(&mut self, mem: &mut dyn AddressSpace, code: i32) {
        self.last_herrno = code;
        if let Some(ptr) = self.herrno_ptr {
            mem.write_u32(ptr, code as u32);
        }
    }
}

impl Default for BsdSocketState {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for BsdSocketState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BsdSocketState")
            .field("open_sockets", &self.sockets.len())
            .field("last_errno", &self.last_errno)
            .finish()
    }
}

// --- struct sockaddr_in <-> guest memory ---
//
// Real layout (a real Roadshow NDK's <sys/socket.h>/<netinet/in.h>,
// 4.3BSD-style *with* sin_len, 16 bytes total): sin_len(1) +
// sin_family(1) + sin_port(2, network/big-endian) + sin_addr(4,
// network/big-endian) + sin_zero[8] (padding).

const SOCKADDR_IN_SIZE: u32 = 16;

fn read_sockaddr_in(mem: &dyn AddressSpace, addr: u32) -> SocketAddrV4 {
    let port = mem.read_u16(addr.wrapping_add(2));
    let ip = mem.read_u32(addr.wrapping_add(4));
    SocketAddrV4::new(Ipv4Addr::from(ip), port)
}

fn write_sockaddr_in(mem: &mut dyn AddressSpace, addr: u32, sa: SocketAddrV4) {
    mem.write_u8(addr, SOCKADDR_IN_SIZE as u8);
    mem.write_u8(addr.wrapping_add(1), AF_INET as u8);
    mem.write_u16(addr.wrapping_add(2), sa.port());
    mem.write_u32(addr.wrapping_add(4), u32::from(*sa.ip()));
    for i in 0..8 {
        mem.write_u8(addr.wrapping_add(8 + i), 0);
    }
}

/// Casts a `&mut [u8]` to `&mut [MaybeUninit<u8>]` for `socket2`'s
/// `recv_from`, which (like the rest of the `std`/`socket2` ecosystem's
/// newer, uninitialized-memory-aware I/O APIs) wants a buffer it hasn't
/// been proven safe to assume is initialized. Safe here specifically
/// because `u8` has no invalid bit patterns -- any byte value is a valid
/// `u8`, so treating an already-initialized `&mut [u8]` as `&mut
/// [MaybeUninit<u8>]` can't observe uninitialized memory through it (the
/// bytes already ARE initialized; this cast just relaxes the type-level
/// guarantee `socket2`'s signature asks for, it doesn't weaken what's
/// actually in memory) -- the same reasoning `socket2`'s own
/// documentation gives for this exact pattern.
fn as_uninit_slice(buf: &mut [u8]) -> &mut [std::mem::MaybeUninit<u8>] {
    unsafe { &mut *(buf as *mut [u8] as *mut [std::mem::MaybeUninit<u8>]) }
}

// --- LVO handlers ---

/// `socket(domain, type, protocol)`. `D0` = a new socket fd, or `-1`
/// with `Errno()` set. Only `AF_INET`/`SOCK_STREAM`/`SOCK_DGRAM` are
/// supported (see the module docs); anything else is `EOPNOTSUPP`.
fn socket_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let domain = ctx.cpu.data_register(DataRegister(0)) as i32;
    let type_ = ctx.cpu.data_register(DataRegister(1)) as i32;

    let fail = |ctx: &mut HandlerContext<'_, C>, code: i32| {
        ctx.bsdsocket.set_errno(ctx.mem, code);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    };

    if ctx.bsdsocket.lowest_free_fd().is_none() {
        fail(ctx, EMFILE);
        return Ok(());
    }
    if domain != AF_INET {
        fail(ctx, EOPNOTSUPP);
        return Ok(());
    }
    let sock_type = match type_ {
        SOCK_STREAM => Type::STREAM,
        SOCK_DGRAM => Type::DGRAM,
        _ => {
            fail(ctx, EOPNOTSUPP);
            return Ok(());
        }
    };
    let socket = match Socket::new(Domain::IPV4, sock_type, None) {
        Ok(s) => s,
        Err(e) => {
            let code = translate_errno(&e);
            fail(ctx, code);
            return Ok(());
        }
    };
    // Blocking by default -- the real BSD/AmigaOS default (see the
    // module docs' "Blocking by default" section). Non-blocking mode is
    // only entered via an explicit IoctlSocket(fd, FIONBIO, ...) call.

    let id = ctx
        .bsdsocket
        .lowest_free_fd()
        .expect("checked for a free descriptor above");
    ctx.bsdsocket.sockets.insert(id, SocketEntry::new(socket));
    ctx.bsdsocket.set_errno(ctx.mem, 0);
    ctx.cpu.set_data_register(DataRegister(0), id as u32);
    Ok(())
}

/// Shared "look up `fd` or fail with `EBADF`" used by every handler
/// below that needs an existing socket. `f` only takes the `Socket`
/// itself (every caller already reads whatever it needs from `ctx`
/// beforehand into plain local values -- a guest-memory buffer, a
/// parsed `sockaddr_in` -- so `f`'s body never needs `ctx` at all,
/// keeping this a plain, unremarkable disjoint-borrow: this call
/// borrows only `ctx.bsdsocket.sockets`, which ends before the caller
/// touches `ctx.mem`/`ctx.cpu` again for the result).
fn with_socket<R>(
    ctx: &mut HandlerContext<'_, impl Cpu>,
    fd: i32,
    f: impl FnOnce(&mut Socket) -> R,
) -> Option<R> {
    match ctx.bsdsocket.sockets.get_mut(&fd) {
        Some(entry) => Some(f(&mut entry.socket)),
        None => {
            ctx.bsdsocket.set_errno(ctx.mem, EBADF);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            None
        }
    }
}

/// `bind(sock, name, namelen)`. `D0` = `0`, or `-1` with `Errno()` set.
fn bind_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let target = ctx
        .bsdsocket
        .bind_address(read_sockaddr_in(ctx.mem, name_ptr));

    let Some(result) = with_socket(ctx, fd, |socket| {
        let sa = target?;
        socket
            .bind(&SockAddr::from(std::net::SocketAddr::V4(sa)))
            .map_err(|e| translate_errno(&e))
    }) else {
        return Ok(());
    };
    match result {
        Ok(()) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Err(code) => {
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// With [`NetAccess::Loopback`], binds `socket` to `127.0.0.1` and a free
/// port if it has no address yet: on its first `listen()` or `sendto()`,
/// the host would bind it to the wildcard address, where other hosts
/// reach it.
fn bind_loopback_if_unbound(access: NetAccess, socket: &Socket) -> std::io::Result<()> {
    if access != NetAccess::Loopback {
        return Ok(());
    }
    // An unbound socket has port 0; Windows reports no address at all.
    let unbound = socket.local_addr().map_or(true, |sa| {
        sa.as_socket_ipv4().is_none_or(|sa| sa.port() == 0)
    });
    if unbound {
        let lo = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        socket.bind(&SockAddr::from(std::net::SocketAddr::V4(lo)))?;
    }
    Ok(())
}

/// `listen(sock, backlog)`. `D0` = `0`, or `-1` with `Errno()` set.
fn listen_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let backlog = ctx.cpu.data_register(DataRegister(1)) as i32;
    let access = ctx.bsdsocket.access;

    let Some(result) = with_socket(ctx, fd, |socket| {
        bind_loopback_if_unbound(access, socket)?;
        socket.listen(backlog.max(1))
    }) else {
        return Ok(());
    };
    match result {
        Ok(()) => {
            if let Some(entry) = ctx.bsdsocket.sockets.get_mut(&fd) {
                entry.is_listener = true;
            }
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `accept(sock, addr, addrlen)`. `D0` = a new fd for the accepted
/// connection, or `-1` with `Errno()` set (`EAGAIN` when nothing is
/// waiting, on a listening socket the guest explicitly put into
/// non-blocking mode via `IoctlSocket(fd, FIONBIO, ...)` -- see the
/// module docs' "Blocking by default" section; a plain blocking `accept`
/// just blocks the host thread until a connection arrives, matching real
/// semantics). The accepted socket itself is left in the OS default
/// blocking mode too (real BSD `accept()` never forces non-blocking on
/// the accepted socket regardless of the listener's own mode).
/// `addr`/`addrlen`: if `addr` is non-`NULL`, the peer's address is
/// written there.
fn accept_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let addr_ptr = ctx.cpu.address_register(AddressRegister(0));

    if ctx.bsdsocket.lowest_free_fd().is_none() {
        ctx.bsdsocket.set_errno(ctx.mem, EMFILE);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    }

    let Some(result) = with_socket(ctx, fd, |socket| socket.accept()) else {
        return Ok(());
    };
    match result {
        Ok((accepted, peer)) => {
            if addr_ptr != 0
                && let Some(peer) = peer.as_socket_ipv4()
            {
                write_sockaddr_in(ctx.mem, addr_ptr, peer);
            }
            let id = ctx
                .bsdsocket
                .lowest_free_fd()
                .expect("checked for a free descriptor above");
            let mut entry = SocketEntry::new(accepted);
            entry.connected = true;
            ctx.bsdsocket.sockets.insert(id, entry);
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), id as u32);
            if let Some(peer) = peer.as_socket_ipv4() {
                *ctx.call_detail = Some(format!("accept <- {peer} -> ok (fd {id}, was fd {fd})"));
            }
        }
        // EAGAIN ("nothing waiting yet") is the overwhelmingly common
        // outcome of a guest's own accept-loop polling -- not logged,
        // same "meaningful events only" posture the module docs'
        // SnoopDos-style logging already has for everything else (see
        // crate::dispatch's OpenLibrary/Open call_detail precedent).
        Err(e) if translate_errno(&e) == EAGAIN => {
            ctx.bsdsocket.set_errno(ctx.mem, EAGAIN);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            *ctx.call_detail = Some(format!("accept (fd {fd}) -> failed (errno {code})"));
        }
    }
    Ok(())
}

/// `connect(sock, name, namelen)`. `D0` = `0` on an immediate connect
/// (rare for TCP), or `-1` with `Errno()` set to `EINPROGRESS` (the
/// non-blocking connect is under way -- a real caller retries `connect()`
/// to observe completion, exactly like a real non-blocking BSD socket;
/// see [`crate::bsdsocket`]'s module docs on why there's no separate
/// blocking mode) or a real failure code.
fn connect_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let sa = read_sockaddr_in(ctx.mem, name_ptr);
    let target = ctx.bsdsocket.destination(sa);

    let Some(result) = with_socket(ctx, fd, |socket| {
        target.map(|sa| socket.connect(&SockAddr::from(std::net::SocketAddr::V4(sa))))
    }) else {
        return Ok(());
    };
    let result = match result {
        Ok(result) => result,
        Err(code) => {
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            *ctx.call_detail = Some(format!(
                "connect -> {sa} (fd {fd}) -> failed (errno {code})"
            ));
            return Ok(());
        }
    };
    match result {
        Ok(()) => {
            if let Some(entry) = ctx.bsdsocket.sockets.get_mut(&fd) {
                entry.connected = true;
            }
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
            *ctx.call_detail = Some(format!("connect -> {sa} (fd {fd}) -> ok"));
        }
        Err(e) if is_connect_in_progress(&e) => {
            if let Some(entry) = ctx.bsdsocket.sockets.get_mut(&fd) {
                entry.connected = true;
            }
            ctx.bsdsocket.set_errno(ctx.mem, EINPROGRESS);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            *ctx.call_detail = Some(format!("connect -> {sa} (fd {fd}) -> in progress"));
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            *ctx.call_detail = Some(format!(
                "connect -> {sa} (fd {fd}) -> failed (errno {code})"
            ));
        }
    }
    Ok(())
}

/// Whether a non-blocking `connect()`'s error just means "still in
/// progress" (`EINPROGRESS` on Unix, `WSAEWOULDBLOCK`/`WSAEINPROGRESS`
/// on Windows) -- checked against the *raw* OS error code, not
/// `std::io::Error::kind()`: this runtime once wrongly assumed
/// `ErrorKind::WouldBlock` covered it, but empirically (a real
/// non-blocking loopback `connect()` during development)
/// `EINPROGRESS`'s kind is `ErrorKind::InProgress` -- a *different*,
/// still-unstable-to-match `std` variant on this toolchain (rustc
/// 1.97), not `WouldBlock` at all. `WouldBlock` is still checked too, in
/// case some platform reports it that way instead.
fn is_connect_in_progress(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    match e.raw_os_error() {
        #[cfg(unix)]
        Some(code) if code == libc::EINPROGRESS => true,
        // WSAEWOULDBLOCK / WSAEINPROGRESS -- stable, well-known Windows
        // Sockets error codes; hardcoded rather than pulled from a
        // crate since `libc` doesn't cover WinSock-specific numbering.
        #[cfg(windows)]
        Some(10035) | Some(10036) => true,
        _ => false,
    }
}

/// Clamps a guest-supplied byte length to the guest's own address
/// space size: no real guest buffer can ever be larger than all of
/// guest memory, so anything above that is necessarily a bogus or
/// hostile length register, not a legitimately huge real buffer.
/// `Send`/`Recv`/`SendTo`/`RecvFrom`/`SendMsg`/`RecvMsg` all take a
/// raw, unchecked 32-bit length straight from a guest register or
/// `struct iovec`; without this, a single call with `len` near
/// `u32::MAX` would try to allocate up to 4 GiB in one `vec![0u8; n]`,
/// which aborts the whole host process on allocation failure (not a
/// catchable panic).
fn clamp_guest_len(mem: &dyn AddressSpace, len: u32) -> usize {
    (len as usize).min(mem.len())
}

/// `send(sock, buf, len, flags)`. `D0` = bytes sent, or `-1` with
/// `Errno()` set (`EAGAIN` if it would block).
fn send_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let buf_ptr = ctx.cpu.address_register(AddressRegister(0));
    let len = ctx.cpu.data_register(DataRegister(1));

    let mut buf = vec![0u8; clamp_guest_len(ctx.mem, len)];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ctx.mem.read_u8(buf_ptr.wrapping_add(i as u32));
    }

    let Some(result) = with_socket(ctx, fd, |socket| socket.write(&buf)) else {
        return Ok(());
    };
    match result {
        Ok(n) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), n as u32);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `recv(sock, buf, len, flags)`. `D0` = bytes received (`0` at EOF), or
/// `-1` with `Errno()` set (`EAGAIN` if it would block). `MSG_PEEK`
/// (the only flag this backend interprets) reads via `socket2::Socket::
/// peek` instead of a real consuming read -- a genuine host `recv(2,
/// MSG_PEEK)`, not a synthetic re-buffer, so a subsequent ordinary
/// `recv` on the same socket sees the same bytes again, exactly like
/// real `MSG_PEEK`. Every other flag (`MSG_OOB`/`MSG_WAITALL`/...) is
/// silently ignored, same posture as `send`'s own unconsulted `flags`.
fn recv_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let buf_ptr = ctx.cpu.address_register(AddressRegister(0));
    let len = ctx.cpu.data_register(DataRegister(1));
    let flags = ctx.cpu.data_register(DataRegister(2)) as i32;
    let peek = flags & MSG_PEEK != 0;

    let mut buf = vec![0u8; clamp_guest_len(ctx.mem, len)];
    let Some(result) = with_socket(ctx, fd, |socket| {
        if peek {
            socket.peek(as_uninit_slice(&mut buf))
        } else {
            socket.read(&mut buf)
        }
    }) else {
        return Ok(());
    };
    match result {
        Ok(n) => {
            for (i, &b) in buf[..n].iter().enumerate() {
                ctx.mem.write_u8(buf_ptr.wrapping_add(i as u32), b);
            }
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), n as u32);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `sendto(sock, buf, len, flags, to, tolen)`. `D0` = bytes sent, or
/// `-1` with `Errno()` set.
fn sendto_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let buf_ptr = ctx.cpu.address_register(AddressRegister(0));
    let len = ctx.cpu.data_register(DataRegister(1));
    let to_ptr = ctx.cpu.address_register(AddressRegister(1));
    let target = ctx.bsdsocket.destination(read_sockaddr_in(ctx.mem, to_ptr));

    let mut buf = vec![0u8; clamp_guest_len(ctx.mem, len)];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ctx.mem.read_u8(buf_ptr.wrapping_add(i as u32));
    }

    let access = ctx.bsdsocket.access;
    let Some(result) = with_socket(ctx, fd, |socket| {
        let to = target?;
        bind_loopback_if_unbound(access, socket).map_err(|e| translate_errno(&e))?;
        socket
            .send_to(&buf, &SockAddr::from(std::net::SocketAddr::V4(to)))
            .map_err(|e| translate_errno(&e))
    }) else {
        return Ok(());
    };
    match result {
        Ok(n) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), n as u32);
        }
        Err(code) => {
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `recvfrom(sock, buf, len, flags, addr, addrlen)`. `D0` = bytes
/// received, or `-1` with `Errno()` set. `addr`: if non-`NULL`, the
/// sender's address is written there.
fn recvfrom_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let buf_ptr = ctx.cpu.address_register(AddressRegister(0));
    let len = ctx.cpu.data_register(DataRegister(1));
    let addr_ptr = ctx.cpu.address_register(AddressRegister(1));

    let mut buf = vec![0u8; clamp_guest_len(ctx.mem, len)];
    let Some(result) = with_socket(ctx, fd, |socket| {
        socket.recv_from(as_uninit_slice(&mut buf))
    }) else {
        return Ok(());
    };
    match result {
        Ok((n, from)) => {
            for (i, &b) in buf[..n].iter().enumerate() {
                ctx.mem.write_u8(buf_ptr.wrapping_add(i as u32), b);
            }
            if addr_ptr != 0
                && let Some(from) = from.as_socket_ipv4()
            {
                write_sockaddr_in(ctx.mem, addr_ptr, from);
            }
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), n as u32);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

// --- sendmsg/recvmsg: real `struct msghdr`/`struct iovec` scatter-
// gather -- a real `<sys/socket.h>`/`<sys/uio.h>` (Roadshow) layout, not
// invented. `msg_name`/`msg_namelen` (addressed send, e.g. UDP) and
// `msg_control`/`msg_controllen` (ancillary data) are read but not
// acted on -- no real corpus binary or conformance test exercises
// either yet (`bsdsocktest`'s own sendmsg/recvmsg tests both zero the
// whole struct via `memset` and only ever set `msg_iov`/`msg_iovlen`,
// i.e. a connected-socket, no-ancillary-data scatter/gather send/recv,
// same shape `send`/`recv` already cover, just split across multiple
// buffers). `msg_flags` (recvmsg's own output field) is always left
// `0` -- no `MSG_TRUNC` detection, since that only matters for a
// datagram recv into a too-small buffer, which isn't the tested shape
// either.

/// `struct iovec` size (`iov_base`/`iov_len`, 4 bytes each -- no
/// padding on `m68k`).
const IOVEC_SIZE: u32 = 8;

/// Reads `msg_iov`/`msg_iovlen` from a `struct msghdr` at `msg_ptr`
/// (offsets `8`/`12` -- see this section's own doc for the full field
/// layout) as a list of `(base, len)` pairs.
fn read_iovecs(mem: &dyn AddressSpace, msg_ptr: u32) -> Vec<(u32, u32)> {
    let iov_ptr = mem.read_u32(msg_ptr.wrapping_add(8));
    let iov_len = mem.read_u32(msg_ptr.wrapping_add(12));
    // `iov_len` is a raw, unchecked guest register -- cap the number of
    // entries walked to however many whole `struct iovec`s could even
    // fit in guest memory, the same "can't be real" reasoning as
    // clamp_guest_len's doc: an `msg_iovlen` claiming more entries than
    // that is necessarily bogus, not a real scatter/gather list, and
    // would otherwise drive an up-to-4-billion-iteration loop here.
    let max_entries = mem.len() as u32 / IOVEC_SIZE;
    let iov_len = iov_len.min(max_entries);
    (0..iov_len)
        .map(|i| {
            let entry = iov_ptr.wrapping_add(i * IOVEC_SIZE);
            (mem.read_u32(entry), mem.read_u32(entry.wrapping_add(4)))
        })
        .collect()
}

/// `sendmsg(sock, msg, flags)`. `D0` = number of bytes sent, or `-1`
/// with `Errno()` set. Gathers every `iovec`'s bytes (in order) into
/// one buffer and sends it as a single real `send(2)` call -- see this
/// section's own doc for why `msg_name`/`msg_control` aren't consulted.
fn sendmsg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let msg_ptr = ctx.cpu.address_register(AddressRegister(0));

    let mut buf = Vec::new();
    for (base, len) in read_iovecs(ctx.mem, msg_ptr) {
        let len = clamp_guest_len(ctx.mem, len) as u32;
        // Each entry is clamped, but a garbage msghdr could still name
        // millions of them: the total can't exceed guest memory either
        // (recvmsg already bounds its sum the same way).
        if buf.len() as u64 + u64::from(len) > ctx.mem.len() as u64 {
            ctx.bsdsocket.set_errno(ctx.mem, EMSGSIZE);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            return Ok(());
        }
        for i in 0..len {
            buf.push(ctx.mem.read_u8(base.wrapping_add(i)));
        }
    }

    let Some(result) = with_socket(ctx, fd, |socket| socket.send(&buf)) else {
        return Ok(());
    };
    match result {
        Ok(n) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), n as u32);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `recvmsg(sock, msg, flags)`. `D0` = number of bytes received, or
/// `-1` with `Errno()` set. Receives into one buffer sized to the sum
/// of every `iovec`'s length, then scatters the real bytes received
/// back across the `iovec`s in order (a short read only fills as many
/// `iovec`s -- and as much of the final one -- as the byte count
/// covers, matching real scatter semantics). `msg_flags` is always
/// written `0` -- see this section's own doc.
fn recvmsg_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let msg_ptr = ctx.cpu.address_register(AddressRegister(0));

    let iovecs = read_iovecs(ctx.mem, msg_ptr);
    // Saturating, not a plain `.sum()`: each individual `len` is already
    // capped by `read_iovecs`' own entry-count cap to fit in guest
    // memory, but enough entries could still sum past `u32::MAX` --
    // saturate rather than silently wrapping to a too-small total.
    let total_len: u32 = iovecs
        .iter()
        .fold(0u32, |acc, &(_, len)| acc.saturating_add(len));
    let mut buf = vec![0u8; clamp_guest_len(ctx.mem, total_len)];

    let Some(result) = with_socket(ctx, fd, |socket| socket.recv(as_uninit_slice(&mut buf))) else {
        return Ok(());
    };
    match result {
        Ok(n) => {
            let mut remaining = n;
            let mut src = 0usize;
            for (base, len) in iovecs {
                if remaining == 0 {
                    break;
                }
                let take = remaining.min(len as usize);
                for i in 0..take {
                    ctx.mem.write_u8(base.wrapping_add(i as u32), buf[src + i]);
                }
                src += take;
                remaining -= take;
            }
            ctx.mem.write_u32(msg_ptr.wrapping_add(24), 0); // msg_flags
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), n as u32);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// Reads a real AmigaOS `struct timeval` (`<devices/timer.h>`'s
/// `tv_secs`/`tv_micro` naming, 4 bytes each -- see the module docs'
/// "Blocking by default" section's sibling note on this same AmigaOS-
/// vs-POSIX field-naming gotcha for `WaitSelect`) at `addr` as a
/// [`std::time::Duration`].
fn read_timeval(mem: &dyn AddressSpace, addr: u32) -> std::time::Duration {
    let secs = mem.read_u32(addr);
    let micros = mem.read_u32(addr.wrapping_add(4));
    std::time::Duration::new(secs as u64, micros.wrapping_mul(1000))
}

/// Writes a [`std::time::Duration`] (or `None`, meaning "no timeout",
/// written as all-zero) as a real AmigaOS `struct timeval` at `addr`.
fn write_timeval(mem: &mut dyn AddressSpace, addr: u32, d: Option<std::time::Duration>) {
    let d = d.unwrap_or_default();
    mem.write_u32(addr, d.as_secs() as u32);
    mem.write_u32(addr.wrapping_add(4), d.subsec_micros());
}

/// `setsockopt(sock, level, optname, optval, optlen)`. `D0` = `0`, or
/// `-1` with `Errno()` set (`ENOPROTOOPT`-shaped as `EOPNOTSUPP` for an
/// option this backend doesn't implement -- see the module docs'
/// "setsockopt/getsockopt" section for the exact set covered, chosen to
/// match what a real conformance suite's own `sockopt` test category
/// actually exercises). `optval` is read from guest memory *before* the
/// underlying `socket2` call, matching every other handler's "read
/// whatever's needed from `ctx.mem` first, since `with_socket`'s
/// closure only gets the `Socket` itself" convention.
fn setsockopt_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let level = ctx.cpu.data_register(DataRegister(1)) as i32;
    let optname = ctx.cpu.data_register(DataRegister(2)) as i32;
    let optval_ptr = ctx.cpu.address_register(AddressRegister(0));

    // SO_EVENTMASK has no underlying real host socket option -- it's
    // purely this backend's own bookkeeping for which FD_* bits
    // wait_select_poll's event-synthesis pass should watch for on this
    // socket -- so it's handled directly against BsdSocketState instead
    // of falling into the socket2-backed Apply dispatch below.
    if level == SOL_SOCKET && optname == SO_EVENTMASK {
        let mask = ctx.mem.read_u32(optval_ptr);
        let Some(entry) = ctx.bsdsocket.sockets.get_mut(&fd) else {
            ctx.bsdsocket.set_errno(ctx.mem, EBADF);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            return Ok(());
        };
        entry.event_mask = mask;
        entry.pending_events &= mask; // dropping newly-disarmed bits
        ctx.bsdsocket.set_errno(ctx.mem, 0);
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    enum Apply {
        Bool(bool),
        Size(usize),
        Linger(Option<std::time::Duration>),
        RecvTimeout(Option<std::time::Duration>),
        SendTimeout(Option<std::time::Duration>),
        Nodelay(bool),
        Unsupported,
    }

    let apply = match (level, optname) {
        (SOL_SOCKET, SO_REUSEADDR) => Apply::Bool(ctx.mem.read_u32(optval_ptr) != 0),
        (SOL_SOCKET, SO_KEEPALIVE) => Apply::Bool(ctx.mem.read_u32(optval_ptr) != 0),
        (SOL_SOCKET, SO_SNDBUF) => Apply::Size(ctx.mem.read_u32(optval_ptr) as usize),
        (SOL_SOCKET, SO_RCVBUF) => Apply::Size(ctx.mem.read_u32(optval_ptr) as usize),
        (SOL_SOCKET, SO_LINGER) => {
            let onoff = ctx.mem.read_u32(optval_ptr) != 0;
            let secs = ctx.mem.read_u32(optval_ptr.wrapping_add(4));
            Apply::Linger(onoff.then(|| std::time::Duration::from_secs(secs as u64)))
        }
        (SOL_SOCKET, SO_RCVTIMEO) => {
            let d = read_timeval(ctx.mem, optval_ptr);
            Apply::RecvTimeout((!d.is_zero()).then_some(d))
        }
        (SOL_SOCKET, SO_SNDTIMEO) => {
            let d = read_timeval(ctx.mem, optval_ptr);
            Apply::SendTimeout((!d.is_zero()).then_some(d))
        }
        (IPPROTO_TCP, TCP_NODELAY) => Apply::Nodelay(ctx.mem.read_u32(optval_ptr) != 0),
        _ => Apply::Unsupported,
    };
    if matches!(apply, Apply::Unsupported) {
        ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    }

    let Some(result) = with_socket(ctx, fd, |socket| match apply {
        Apply::Bool(v) if optname == SO_REUSEADDR => socket.set_reuse_address(v),
        Apply::Bool(v) => socket.set_keepalive(v),
        Apply::Size(v) if optname == SO_SNDBUF => socket.set_send_buffer_size(v),
        Apply::Size(v) => socket.set_recv_buffer_size(v),
        Apply::Linger(v) => socket.set_linger(v),
        Apply::RecvTimeout(v) => socket.set_read_timeout(v),
        Apply::SendTimeout(v) => socket.set_write_timeout(v),
        Apply::Nodelay(v) => socket.set_tcp_nodelay(v),
        Apply::Unsupported => unreachable!("filtered out above"),
    }) else {
        return Ok(());
    };
    match result {
        Ok(()) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `getsockopt(sock, level, optname, optval, optlen)`. `D0` = `0`, or
/// `-1` with `Errno()` set. `optlen` (`A1`) is read but never updated
/// (every option this backend implements has a fixed, known size the
/// caller already knows) -- see [`setsockopt_handler`]'s doc for the
/// exact option set and its provenance. `SO_ERROR` is real BSD
/// "read-and-clear" semantics: querying it consumes the socket's
/// pending error (via `socket2`'s own `take_error`), matching a real
/// kernel's own behavior, not just a value roundtrip.
fn getsockopt_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let level = ctx.cpu.data_register(DataRegister(1)) as i32;
    let optname = ctx.cpu.data_register(DataRegister(2)) as i32;
    let optval_ptr = ctx.cpu.address_register(AddressRegister(0));

    if level == SOL_SOCKET && optname == SO_EVENTMASK {
        let Some(entry) = ctx.bsdsocket.sockets.get(&fd) else {
            ctx.bsdsocket.set_errno(ctx.mem, EBADF);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            return Ok(());
        };
        ctx.mem.write_u32(optval_ptr, entry.event_mask);
        ctx.bsdsocket.set_errno(ctx.mem, 0);
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }

    if !matches!(
        (level, optname),
        (SOL_SOCKET, SO_REUSEADDR)
            | (SOL_SOCKET, SO_KEEPALIVE)
            | (SOL_SOCKET, SO_SNDBUF)
            | (SOL_SOCKET, SO_RCVBUF)
            | (SOL_SOCKET, SO_LINGER)
            | (SOL_SOCKET, SO_RCVTIMEO)
            | (SOL_SOCKET, SO_SNDTIMEO)
            | (SOL_SOCKET, SO_ERROR)
            | (SOL_SOCKET, SO_TYPE)
            | (IPPROTO_TCP, TCP_NODELAY)
    ) {
        ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    }

    let Some(entry) = ctx.bsdsocket.sockets.get(&fd) else {
        ctx.bsdsocket.set_errno(ctx.mem, EBADF);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    };
    let socket = &entry.socket;

    let result: std::io::Result<()> = (|| {
        match (level, optname) {
            (SOL_SOCKET, SO_REUSEADDR) => ctx
                .mem
                .write_u32(optval_ptr, socket.reuse_address()? as u32),
            (SOL_SOCKET, SO_KEEPALIVE) => ctx.mem.write_u32(optval_ptr, socket.keepalive()? as u32),
            (SOL_SOCKET, SO_SNDBUF) => ctx
                .mem
                .write_u32(optval_ptr, socket.send_buffer_size()? as u32),
            (SOL_SOCKET, SO_RCVBUF) => ctx
                .mem
                .write_u32(optval_ptr, socket.recv_buffer_size()? as u32),
            (SOL_SOCKET, SO_LINGER) => {
                let linger = socket.linger()?;
                ctx.mem.write_u32(optval_ptr, linger.is_some() as u32);
                ctx.mem.write_u32(
                    optval_ptr.wrapping_add(4),
                    linger.unwrap_or_default().as_secs() as u32,
                );
            }
            (SOL_SOCKET, SO_RCVTIMEO) => write_timeval(ctx.mem, optval_ptr, socket.read_timeout()?),
            (SOL_SOCKET, SO_SNDTIMEO) => {
                write_timeval(ctx.mem, optval_ptr, socket.write_timeout()?)
            }
            (SOL_SOCKET, SO_ERROR) => {
                let code = match socket.take_error()? {
                    Some(e) => translate_errno(&e),
                    None => 0,
                };
                ctx.mem.write_u32(optval_ptr, code as u32);
            }
            (SOL_SOCKET, SO_TYPE) => {
                let t = if socket.r#type()? == Type::DGRAM {
                    SOCK_DGRAM
                } else {
                    SOCK_STREAM
                };
                ctx.mem.write_u32(optval_ptr, t as u32);
            }
            (IPPROTO_TCP, TCP_NODELAY) => {
                ctx.mem.write_u32(optval_ptr, socket.tcp_nodelay()? as u32)
            }
            _ => unreachable!("filtered out above"),
        }
        Ok(())
    })();

    match result {
        Ok(()) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `shutdown(sock, how)`. `D0` = `0`, or `-1` with `Errno()` set.
fn shutdown_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    use std::net::Shutdown;
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let how = ctx.cpu.data_register(DataRegister(1)) as i32;
    let direction = match how {
        0 => Shutdown::Read,
        1 => Shutdown::Write,
        2 => Shutdown::Both,
        _ => {
            ctx.bsdsocket.set_errno(ctx.mem, EINVAL);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            return Ok(());
        }
    };

    let Some(result) = with_socket(ctx, fd, |socket| socket.shutdown(direction)) else {
        return Ok(());
    };
    match result {
        Ok(()) => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `IoctlSocket(sock, req, argp)`. `D0` = `0`, or `-1` with `Errno()`
/// set. `FIONBIO` (set/clear non-blocking mode; `argp` points to a
/// `LONG`, `0` = blocking, nonzero = non-blocking -- see the module
/// docs' "Blocking by default" section) and `FIONREAD` (writes the
/// number of bytes currently available to read into `*argp`, Unix-only
/// via a real `ioctl(2)` on the underlying host socket -- no portable
/// `socket2` equivalent) are implemented. Any other `req` is
/// `EOPNOTSUPP`.
fn ioctl_socket_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let req = ctx.cpu.data_register(DataRegister(1));
    let argp = ctx.cpu.address_register(AddressRegister(0));

    if req == FIONBIO {
        let nonblocking = ctx.mem.read_u32(argp) != 0;
        let Some(result) = with_socket(ctx, fd, |socket| socket.set_nonblocking(nonblocking))
        else {
            return Ok(());
        };
        match result {
            Ok(()) => {
                ctx.bsdsocket.set_errno(ctx.mem, 0);
                ctx.cpu.set_data_register(DataRegister(0), 0);
            }
            Err(e) => {
                let code = translate_errno(&e);
                ctx.bsdsocket.set_errno(ctx.mem, code);
                ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            }
        }
        return Ok(());
    }

    #[cfg(unix)]
    if req == FIONREAD {
        use std::os::unix::io::AsRawFd;
        let Some(result) = with_socket(ctx, fd, |socket| {
            let mut n: libc::c_int = 0;
            let rc = unsafe { libc::ioctl(socket.as_raw_fd(), libc::FIONREAD, &mut n) };
            if rc == 0 {
                Ok(n)
            } else {
                Err(std::io::Error::last_os_error())
            }
        }) else {
            return Ok(());
        };
        match result {
            Ok(n) => {
                ctx.mem.write_u32(argp, n as u32);
                ctx.bsdsocket.set_errno(ctx.mem, 0);
                ctx.cpu.set_data_register(DataRegister(0), 0);
            }
            Err(e) => {
                let code = translate_errno(&e);
                ctx.bsdsocket.set_errno(ctx.mem, code);
                ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            }
        }
        return Ok(());
    }

    ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
    ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    Ok(())
}

/// `getsockname(sock, name, namelen)`. `D0` = `0`, or `-1` with
/// `Errno()` set.
fn getsockname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));

    let Some(result) = with_socket(ctx, fd, |socket| socket.local_addr()) else {
        return Ok(());
    };
    match result {
        Ok(addr) if addr.as_socket_ipv4().is_some() => {
            write_sockaddr_in(ctx.mem, name_ptr, addr.as_socket_ipv4().unwrap());
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Ok(_) => {
            ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `getpeername(sock, name, namelen)`. `D0` = `0`, or `-1` with
/// `Errno()` set (`ENOTCONN` if the socket isn't connected).
fn getpeername_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));

    let Some(result) = with_socket(ctx, fd, |socket| socket.peer_addr()) else {
        return Ok(());
    };
    match result {
        Ok(addr) if addr.as_socket_ipv4().is_some() => {
            write_sockaddr_in(ctx.mem, name_ptr, addr.as_socket_ipv4().unwrap());
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
        Ok(_) => {
            ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `CloseSocket(sock)`. `D0` = `0`, or `-1` with `Errno()` = `EBADF` for
/// an unknown fd.
fn close_socket_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    if ctx.bsdsocket.sockets.remove(&fd).is_some() {
        ctx.bsdsocket.set_errno(ctx.mem, 0);
        ctx.cpu.set_data_register(DataRegister(0), 0);
    } else {
        ctx.bsdsocket.set_errno(ctx.mem, EBADF);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    }
    Ok(())
}

/// `getdtablesize()`. `D0` = [`BsdSocketState::dtablesize`] (starts at
/// [`MAX_OPEN_SOCKETS`], raisable via `SocketBaseTagList(SBTC_DTABLESIZE)`
/// -- see [`socket_base_tag_list_handler`]) -- the real cap this backend
/// enforces, matching real `getdtablesize`'s "the largest fd value plus
/// one this process could ever have" contract closely enough for a
/// caller sizing an `fd_set`-like structure.
fn getdtablesize_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu
        .set_data_register(DataRegister(0), ctx.bsdsocket.dtablesize);
    Ok(())
}

// --- WaitSelect: real fd_set <-> guest memory, real poll(2) ---

/// `sizeof(fd_set)`: `FD_SETSIZE` (256) bits, packed into 32-bit words
/// (`fd_mask`) -- a real `<sys/socket.h>` layout (confirmed against a
/// real Roadshow NDK), 8 longwords = 32 bytes. Only used from
/// `wait_select_poll`'s `#[cfg(unix)]` half (issue #61), hence the
/// `allow` on non-Unix targets, same as this section's three
/// functions below.
#[cfg_attr(not(unix), allow(dead_code))]
const FD_SET_BYTES: u32 = 32;

/// Whether `fd` is a member of the `fd_set` at `addr` (`FD_ISSET`'s own
/// semantics, translated to guest memory).
#[cfg_attr(not(unix), allow(dead_code))]
fn fd_set_test(mem: &dyn AddressSpace, addr: u32, fd: i32) -> bool {
    if !(0..256).contains(&fd) {
        return false;
    }
    let word = mem.read_u32(addr.wrapping_add((fd as u32 / 32) * 4));
    word & (1 << (fd as u32 % 32)) != 0
}

/// The number of longwords of an `fd_set` that hold the descriptors below
/// `nfds`, the only ones `WaitSelect()` may write: a program's `fd_set` is
/// as large as its `FD_SETSIZE`, which can be smaller than this library's
/// (newlib's is 64, 2 longwords), and its other variables follow it.
#[cfg_attr(not(unix), allow(dead_code))]
fn fd_set_words(nfds: i32) -> usize {
    (nfds.max(0) as u32).div_ceil(32).min(FD_SET_BYTES / 4) as usize
}

/// Stores `set` as the `fd_set` at `addr`, unless `addr` is NULL, writing
/// only the longwords that change, as AmiNetXDuo does: a program that
/// passes a larger `nfds` than its `FD_SETSIZE` allows, such as
/// `getdtablesize()`, keeps the memory past its set.
#[cfg_attr(not(unix), allow(dead_code))]
fn fd_set_store(mem: &mut dyn AddressSpace, addr: u32, set: &[u32]) {
    if addr == 0 {
        return;
    }
    for (i, &word) in set.iter().enumerate() {
        let word_addr = addr.wrapping_add(i as u32 * 4);
        if mem.read_u32(word_addr) != word {
            mem.write_u32(word_addr, word);
        }
    }
}

/// Ends `WaitSelect()` for a signal in the caller's mask that is pending,
/// whether it was at the call or arrived while waiting: the matched bits
/// are consumed from `tc_SigRecvd` (`recvd` is its value) and reported in
/// `*signals_ptr`, the call returns 0, and the descriptor sets are emptied.
/// No socket is ready, and the autodoc has the sets replaced by the ready
/// subset: a program that tests its sets after a return of 0 must not find
/// the bits it passed in (`bebbosshd` called a blocking `accept()` on a
/// listener whose bit was still set).
fn finish_wait_select_on_signal<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    (recvd, matched, signals_ptr): (u32, u32, u32),
    nfds: i32,
    sets: [u32; 3],
) {
    ctx.mem
        .write_u32(ctx.current_task + exectask::TC_SIGRECVD, recvd & !matched);
    ctx.mem.write_u32(signals_ptr, matched);
    let empty = vec![0; fd_set_words(nfds)];
    for ptr in sets {
        fd_set_store(ctx.mem, ptr, &empty);
    }
    ctx.bsdsocket.set_errno(ctx.mem, 0);
    ctx.cpu.set_data_register(DataRegister(0), 0);
}

/// `WaitSelect(nfds, readfds, writefds, exceptfds, timeout, signals)`.
/// `D0` = the number of ready descriptors (summed across all three
/// sets -- a descriptor ready for both reading and writing counts
/// twice, matching real `select()`'s own return-value convention), `0`
/// if the timeout elapsed with nothing ready, or `-1` with `Errno()`
/// set (`EINTR` if a requested signal was already pending -- see the
/// module docs' "WaitSelect" section). On error, the descriptor sets
/// are left unmodified, matching the real documented contract; on
/// success, each non-`NULL` set is replaced with the subset of ready
/// descriptors (real `FD_ZERO`-then-`FD_SET` semantics), even if that
/// subset is empty.
///
/// `nfds` (`D0`) is the "highest descriptor plus one" bound real
/// `select()` uses -- descriptors `0..nfds` are examined. `timeout`
/// (`A3`) is a real AmigaOS `struct timeval*` (`NULL` = block
/// indefinitely, `{0,0}` = a zero-wait poll). `signals` (`D1`... wait,
/// `A3`... see the LVO table -- `signals` is actually the register-list
/// oddity here: `D1`, per the real Autodoc's own SYNOPSIS, since Exec
/// signal masks are conventionally `D`-register arguments even this
/// deep into an otherwise `A`-register-heavy call) is a `ULONG*`
/// user-signal mask, in/out: on input, which signals to also wait on;
/// on output, which of those were actually pending (see the module
/// docs for why this runtime only ever checks that once, up front).
fn wait_select_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let parked = wait_select_body(ctx);
    // Finished or failed, by whichever path: the timeout and the slice's timer
    // entry are spent. Parked: the call comes back for them.
    if !matches!(parked, Ok(true)) {
        let task = ctx.current_task;
        ctx.bsdsocket.select_deadlines.remove(&task);
        ctx.timers.remove_delay(task);
    }
    parked.map(|_| ())
}

/// [`wait_select_handler`]'s call; `Ok(true)` when it parked the task.
fn wait_select_body<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<bool, DispatchError> {
    let nfds = ctx.cpu.data_register(DataRegister(0)) as i32;
    let readfds_ptr = ctx.cpu.address_register(AddressRegister(0));
    let writefds_ptr = ctx.cpu.address_register(AddressRegister(1));
    let exceptfds_ptr = ctx.cpu.address_register(AddressRegister(2));
    let timeout_ptr = ctx.cpu.address_register(AddressRegister(3));
    let signals_ptr = ctx.cpu.data_register(DataRegister(1));

    // The signal-mask check -- see the module docs for why this only
    // ever needs to happen once, before any polling.
    if signals_ptr != 0 {
        let requested = ctx.mem.read_u32(signals_ptr);
        if requested != 0 {
            let recvd = ctx.mem.read_u32(ctx.current_task + exectask::TC_SIGRECVD);
            let matched = recvd & requested;
            if matched != 0 {
                finish_wait_select_on_signal(
                    ctx,
                    (recvd, matched, signals_ptr),
                    nfds,
                    [readfds_ptr, writefds_ptr, exceptfds_ptr],
                );
                return Ok(false);
            }
        }
    }

    wait_select_poll(
        ctx,
        nfds,
        readfds_ptr,
        writefds_ptr,
        exceptfds_ptr,
        timeout_ptr,
        signals_ptr,
    )
}

/// How long [`wait_select_poll`] waits before it looks at its descriptors,
/// Ctrl-C, due timers and wanted signals again, when other tasks exist (it
/// parks, and they run meanwhile); a lone task waits
/// [`WAIT_SELECT_LONE_SLICE_MS`], as it always has.
#[cfg(unix)]
const WAIT_SELECT_SLICE_MS: i32 = 10;

/// The slice of a `WaitSelect` that is the only task.
#[cfg(unix)]
const WAIT_SELECT_LONE_SLICE_MS: i32 = 50;

#[cfg(unix)]
fn wait_select_poll<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    nfds: i32,
    readfds_ptr: u32,
    writefds_ptr: u32,
    exceptfds_ptr: u32,
    timeout_ptr: u32,
    signals_ptr: u32,
) -> Result<bool, DispatchError> {
    use std::os::unix::io::AsRawFd;

    // Which of our own fds are of interest, and in which set(s).
    struct Interest {
        fd: i32,
        read: bool,
        write: bool,
        except: bool,
    }
    let mut interests: Vec<Interest> = Vec::new();
    // Walk our own sockets, not `0..nfds`: `nfds` is a raw guest value
    // (garbage in D0 meant up to 2^31 map lookups) and only fds we hold
    // can be of interest anyway.
    let mut candidate_fds: Vec<i32> = ctx
        .bsdsocket
        .sockets
        .keys()
        .copied()
        .filter(|&fd| fd >= 0 && fd < nfds)
        .collect();
    candidate_fds.sort_unstable();
    for fd in candidate_fds {
        let read = readfds_ptr != 0 && fd_set_test(ctx.mem, readfds_ptr, fd);
        let write = writefds_ptr != 0 && fd_set_test(ctx.mem, writefds_ptr, fd);
        let except = exceptfds_ptr != 0 && fd_set_test(ctx.mem, exceptfds_ptr, fd);
        if read || write || except {
            interests.push(Interest {
                fd,
                read,
                write,
                except,
            });
        }
    }

    let mut pollfds: Vec<libc::pollfd> = interests
        .iter()
        .map(|i| {
            let raw_fd = ctx.bsdsocket.sockets[&i.fd].socket.as_raw_fd();
            let mut events = 0;
            if i.read {
                events |= libc::POLLIN;
            }
            if i.write {
                events |= libc::POLLOUT;
            }
            if i.except {
                events |= libc::POLLPRI;
            }
            libc::pollfd {
                fd: raw_fd,
                events,
                revents: 0,
            }
        })
        .collect();

    // Every SO_EVENTMASK-armed socket rides along in the same real
    // poll(2) call, regardless of nfds/the caller's own fd_sets -- real
    // GetSocketEvents-driven callers call WaitSelect(0, NULL, NULL, NULL,
    // &tv, &sigmask) exactly like this (see the module docs' "SO_
    // EVENTMASK/GetSocketEvents" section), so event detection can't be
    // gated on the caller having also listed the fd explicitly.
    let event_fds: Vec<i32> = ctx
        .bsdsocket
        .sockets
        .iter()
        .filter(|(_, e)| e.event_mask != 0)
        .map(|(&fd, _)| fd)
        .collect();
    let event_pollfds: Vec<libc::pollfd> = event_fds
        .iter()
        .map(|&fd| {
            let entry = &ctx.bsdsocket.sockets[&fd];
            let mut events = 0;
            if entry.event_mask & (FD_READ | FD_ACCEPT | FD_CLOSE) != 0 {
                events |= libc::POLLIN;
            }
            if entry.event_mask & (FD_WRITE | FD_CONNECT) != 0 {
                events |= libc::POLLOUT;
            }
            libc::pollfd {
                fd: entry.socket.as_raw_fd(),
                events,
                revents: 0,
            }
        })
        .collect();
    pollfds.extend(event_pollfds);

    // The deadline is on the run's clock and remembered across the re-traps
    // of a call that parked (issue #651), so it counts from the first entry.
    let task = ctx.current_task;
    let deadline = (timeout_ptr != 0).then(|| {
        let timeout = read_timeval(ctx.mem, timeout_ptr);
        let now = ctx.timers.now();
        *ctx.bsdsocket
            .select_deadlines
            .entry(task)
            .or_insert_with(|| now + timeout)
    });
    let signals_requested = if signals_ptr != 0 {
        ctx.mem.read_u32(signals_ptr)
    } else {
        0
    };
    // With no fds to watch, no timeout and no signal to wake on, nothing
    // could ever end this call: fail loudly instead of hanging the host.
    if pollfds.is_empty() && deadline.is_none() && signals_requested == 0 {
        return Err(DispatchError::HandlerFailed {
            library: "bsdsocket.library".to_string(),
            lvo: -126,
            handler_name: "WaitSelect".to_string(),
            message: "WaitSelect would block forever: no socket of interest, no timeout and \
                      no signal mask to wake on"
                .to_string(),
        });
    }

    // Look without blocking, and when nothing is ready wait a slice (below).
    // A slice rather than one unbounded `poll(2)`: between slices the host
    // can deliver a Ctrl-C, fire a due `timer.device` request and notice a
    // signal the caller asked to be woken by (`WaitSelect(0, NULL, NULL,
    // NULL, NULL, &sigs)` is the usual `Wait()` replacement). A NULL timeout
    // used to be `poll(.., -1)`, which nothing could end (issue #363);
    // EINTR (a host signal) used to surface as errno EIO.
    //
    // The slice is spent, when another task can run, by parking this one
    // (issue #651): the call is re-trapped when the slice ends or a wanted
    // signal arrives. It used to poll in here, so a task idle in `WaitSelect`
    // starved every other task, including the one whose request or signal it
    // was waiting for. Only when nothing else can run does it wait on the
    // descriptors for the rest of the slice, as before.
    let ready = loop {
        let polled = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 0) };
        if polled > 0 {
            ctx.timers.remove_delay(task);
            break polled;
        }
        if polled < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                let code = translate_errno(&err);
                if signals_ptr != 0 {
                    ctx.mem.write_u32(signals_ptr, 0);
                }
                ctx.timers.remove_delay(task);
                ctx.bsdsocket.set_errno(ctx.mem, code);
                ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
                return Ok(false);
            }
        }
        // Nothing ready yet (or interrupted): let the host world in.
        exectask::fold_pending_host_break(ctx.mem, ctx.tasks);
        ctx.timers.fire_due(ctx.mem, ctx.tasks);
        if signals_requested != 0 {
            let recvd = ctx.mem.read_u32(task + exectask::TC_SIGRECVD);
            let matched = recvd & signals_requested;
            if matched != 0 {
                ctx.timers.remove_delay(task);
                finish_wait_select_on_signal(
                    ctx,
                    (recvd, matched, signals_ptr),
                    nfds,
                    [readfds_ptr, writefds_ptr, exceptfds_ptr],
                );
                return Ok(false);
            }
        }
        let now = ctx.timers.now();
        if deadline.is_some_and(|d| now >= d) {
            ctx.timers.remove_delay(task);
            break 0;
        }

        // Wait a slice, no longer than the timeout has left. The slice's end
        // is a timer entry like a `Delay`'s, which a re-trap finds again.
        let base = std::time::Duration::from_millis(if ctx.tasks.has_others() {
            WAIT_SELECT_SLICE_MS as u64
        } else {
            WAIT_SELECT_LONE_SLICE_MS as u64
        });
        let slice = deadline.map_or(base, |d| d.saturating_duration_since(now).min(base));
        let slice_end = ctx.timers.delay_deadline(task, slice);
        if now >= slice_end {
            // The slice is over: look at the descriptors again.
            ctx.timers.remove_delay(task);
            continue;
        }
        if crate::execint::retry_after_softints(ctx)? {
            return Ok(true);
        }
        if ctx
            .tasks
            .block_current_on_select(ctx.cpu, ctx.mem, ctx.trap_pc, signals_requested)
            .is_ok()
        {
            return Ok(true);
        }
        // No other task can run. Wait for the descriptors until something else
        // falls due (another task's timer: it may make a task ready) or the
        // slice ends, whichever is first; then let the clock catch up (under
        // `--clock-mhz`, it advances emulated time by what really passed).
        let wake = ctx
            .timers
            .earliest_deadline_but_delay_of(task)
            .map_or(slice_end, |other| other.min(slice_end));
        let left = wake.saturating_duration_since(ctx.timers.now());
        let left_ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        let polled =
            unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, left_ms) };
        if polled > 0 {
            ctx.timers.remove_delay(task);
            break polled;
        }
        ctx.timers.sleep_until(wake);
        ctx.timers.fire_due(ctx.mem, ctx.tasks);
        if wake >= slice_end {
            ctx.timers.remove_delay(task);
        }
    };

    if signals_ptr != 0 {
        ctx.mem.write_u32(signals_ptr, 0);
    }

    if ready < 0 {
        let code = translate_errno(&std::io::Error::last_os_error());
        ctx.bsdsocket.set_errno(ctx.mem, code);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(false);
    }

    // The interests are all below nfds, so their bits are in these words.
    let words = fd_set_words(nfds);
    let mut read_set = vec![0u32; words];
    let mut write_set = vec![0u32; words];
    let mut except_set = vec![0u32; words];
    let add = |set: &mut Vec<u32>, fd: i32| set[fd as usize / 32] |= 1 << (fd % 32);
    let mut count = 0u32;
    for (interest, pfd) in interests.iter().zip(pollfds.iter()) {
        let revents = pfd.revents;
        if interest.read && revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            add(&mut read_set, interest.fd);
            count += 1;
        }
        if interest.write && revents & (libc::POLLOUT | libc::POLLERR) != 0 {
            add(&mut write_set, interest.fd);
            count += 1;
        }
        if interest.except && revents & libc::POLLPRI != 0 {
            add(&mut except_set, interest.fd);
            count += 1;
        }
    }
    fd_set_store(ctx.mem, readfds_ptr, &read_set);
    fd_set_store(ctx.mem, writefds_ptr, &write_set);
    fd_set_store(ctx.mem, exceptfds_ptr, &except_set);

    // Classify each event-armed socket's real poll(2) result into FD_*
    // bits (see the module docs' "SO_EVENTMASK/GetSocketEvents" section
    // for the full rationale) and queue newly-detected ones onto
    // pending_events, for get_socket_events_handler to drain later.
    // Deliberately does NOT attempt FD_CONNECT: a connected TCP socket's
    // send buffer is essentially always POLLOUT-ready, so treating that
    // as "connect just completed" would fire on every single WaitSelect
    // call rather than once -- a real caller either sees its own
    // synchronous connect() return 0 (no event needed) or hits a
    // fast-completing loopback non-blocking connect the same way; both
    // are documented-acceptable outcomes bsdsocktest's own FD_CONNECT
    // test tolerates.
    let mut any_new_event = false;
    for (i, &fd) in event_fds.iter().enumerate() {
        let revents = pollfds[interests.len() + i].revents;
        let Some(entry) = ctx.bsdsocket.sockets.get(&fd) else {
            continue;
        };
        let armed = entry.event_mask;
        let is_listener = entry.is_listener;
        let connected = entry.connected;
        let mut new_bits = 0u32;
        if revents & libc::POLLIN != 0 {
            if is_listener {
                if armed & FD_ACCEPT != 0 {
                    new_bits |= FD_ACCEPT;
                }
            } else if armed & FD_READ != 0 {
                new_bits |= FD_READ;
            } else if armed & FD_CLOSE != 0 {
                // POLLIN alone doesn't distinguish "real data arrived"
                // from "peer closed" (EOF also reads as readable) --
                // only relevant when FD_READ isn't also armed (if it
                // were, the branch above already claims this readiness
                // as FD_READ, matching real FD_READ's own "readable,
                // including at EOF" definition). Disambiguate with a
                // real zero-consuming peek: 0 bytes back means EOF.
                let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 1];
                if matches!(entry.socket.peek(&mut buf), Ok(0)) {
                    new_bits |= FD_CLOSE;
                }
            }
        }
        // POLLHUP/POLLOUT are connection-lifecycle signals: gate them on
        // a connection ever having existed (see SocketEntry::connected's
        // doc -- Linux reports both on never-connected TCP sockets).
        if revents & libc::POLLHUP != 0 && connected && armed & FD_CLOSE != 0 {
            new_bits |= FD_CLOSE;
        }
        if revents & libc::POLLOUT != 0 && !is_listener && connected && armed & FD_WRITE != 0 {
            new_bits |= FD_WRITE;
        }
        if revents & libc::POLLERR != 0 && armed & FD_ERROR != 0 {
            new_bits |= FD_ERROR;
        }
        if new_bits != 0 {
            if let Some(entry) = ctx.bsdsocket.sockets.get_mut(&fd) {
                entry.pending_events |= new_bits;
            }
            any_new_event = true;
        }
    }
    if any_new_event && ctx.bsdsocket.sigeventmask != 0 {
        let recvd = ctx.mem.read_u32(ctx.current_task + exectask::TC_SIGRECVD);
        ctx.mem.write_u32(
            ctx.current_task + exectask::TC_SIGRECVD,
            recvd | ctx.bsdsocket.sigeventmask,
        );
    }

    ctx.bsdsocket.set_errno(ctx.mem, 0);
    ctx.cpu.set_data_register(DataRegister(0), count);
    Ok(false)
}

#[cfg(not(unix))]
fn wait_select_poll<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    _nfds: i32,
    _readfds_ptr: u32,
    _writefds_ptr: u32,
    _exceptfds_ptr: u32,
    _timeout_ptr: u32,
    _signals_ptr: u32,
) -> Result<bool, DispatchError> {
    // See the module docs' "WaitSelect" section: this runtime's own
    // Windows support is unverified at runtime, so this honestly
    // reports "not supported" rather than guessing at a WSAPoll-based
    // implementation nobody has run.
    ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
    ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    Ok(false)
}

/// `Errno()`. `D0` = the last error code any handler here set (`0` if
/// the last call succeeded, or if no call has been made yet).
fn errno_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu
        .set_data_register(DataRegister(0), ctx.bsdsocket.last_errno as u32);
    Ok(())
}

/// `SetErrnoPtr(errno_ptr, size)`. No return value. `size` (`D0`) is
/// `1` (`BYTE`)/`2` (`WORD`)/`4` (`LONG`) -- real `bsdsocket.library`
/// allows all three, for C runtimes whose own `errno` variable isn't
/// necessarily a full `LONG` (see [`BsdSocketState::errno_ptr_size`]).
/// Any other size falls back to `4`, matching real `SetErrnoPtr`'s own
/// "unrecognized size defaults to `LONG`" behavior.
fn set_errno_ptr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ptr = ctx.cpu.address_register(AddressRegister(0));
    let size = ctx.cpu.data_register(DataRegister(0));
    ctx.bsdsocket.errno_ptr = if ptr == 0 { None } else { Some(ptr) };
    ctx.bsdsocket.errno_ptr_size = match size {
        1 | 2 => size as u8,
        _ => 4,
    };
    Ok(())
}

/// `Inet_NtoA(ip)`. `D0` = a pointer to a NUL-terminated dotted-decimal
/// string (e.g. `"127.0.0.1"`), valid until the next `Inet_NtoA` call --
/// real `Inet_NtoA`'s own documented contract (a reused static buffer,
/// not a fresh allocation per call).
fn inet_ntoa_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ip = ctx.cpu.data_register(DataRegister(0));
    let addr = Ipv4Addr::from(ip);
    let text = addr.to_string();

    let buf_addr = match ctx.bsdsocket.ntoa_buf {
        Some(addr) => addr,
        None => {
            // "###.###.###.###\0" -- 16 bytes is enough for any IPv4
            // dotted-decimal string plus its NUL terminator.
            let addr =
                ctx.heap
                    .alloc(&mut *ctx.mem, 16)
                    .map_err(|e| DispatchError::HandlerFailed {
                        library: "bsdsocket.library".to_string(),
                        lvo: -174,
                        handler_name: "Inet_NtoA".to_string(),
                        message: format!("Inet_NtoA: guest heap allocation failed: {e}"),
                    })?;
            ctx.bsdsocket.ntoa_buf = Some(addr);
            addr
        }
    };
    crate::guestmem::write_c_string(ctx.mem, buf_addr, text.as_bytes());
    ctx.cpu.set_data_register(DataRegister(0), buf_addr);
    Ok(())
}

/// `inet_addr(cp)`. `D0` = the parsed IPv4 address as a big-endian
/// `ULONG` (network byte order, matching `struct in_addr`'s own
/// `s_addr`), or `0xFFFFFFFF` (`INADDR_NONE`) if `cp` is `NULL` or no
/// address in [`parse_inet_aton`]'s 4.3BSD forms (`"0x7f.1"`, `"0177.0.0.1"`,
/// `"10.1.2"`), as AmiNetXDuo's `inet_addr()` reads it.
fn inet_addr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let cp_ptr = ctx.cpu.address_register(AddressRegister(0));
    let parsed = (cp_ptr != 0)
        .then(|| parse_inet_aton(&crate::guestmem::read_c_string(ctx.mem, cp_ptr)))
        .flatten();
    ctx.cpu
        .set_data_register(DataRegister(0), parsed.unwrap_or(0xFFFF_FFFF));
    Ok(())
}

/// `inet_network(cp)`. `D0` = the network number `cp` names
/// ([`parse_inet_network`]: each part a byte, right-aligned, so
/// `"192.168.1"` is `0x00C0A801`), or `-1` (`INADDR_NONE`) if `cp` is
/// `NULL` or no such number. Real BSD documents `inet_network`'s result as
/// host byte order, which on big-endian m68k is the same bit pattern as
/// network order. A full four-part address reads as [`inet_addr_handler`]'s
/// does, confirmed against `bsdsocktest`'s own worked example (`"10.0.0.0"`
/// -> `0x0a000000`).
/// `"255.255.255.255"` is the valid network number `0xFFFFFFFF`, which is
/// also the `INADDR_NONE` error return: a caller can't tell them apart, as
/// with BSD's and AmiNetXDuo's.
fn inet_network_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let cp_ptr = ctx.cpu.address_register(AddressRegister(0));
    let parsed = (cp_ptr != 0)
        .then(|| parse_inet_network(&crate::guestmem::read_c_string(ctx.mem, cp_ptr)))
        .flatten();
    ctx.cpu
        .set_data_register(DataRegister(0), parsed.unwrap_or(0xFFFF_FFFF));
    Ok(())
}

// --- Inet_LnaOf/Inet_NetOf/Inet_MakeAddr: classic 4.3BSD classful
// address splitting -- real `IN_CLASSA`/`IN_CLASSB`/`IN_CLASSC` masks
// (`<netinet/in.h>`), independently confirmed against `bsdsocktest`'s
// own worked example (`10.1.2.3` -> net `0x0a`, host `0x010203`). None
// of these three need an explicit `ntohl`/`htonl` byte-swap: `m68k` is
// big-endian, so real network byte order and the guest's own native
// register value already coincide -- the `in_addr_t` these functions
// take/return is exactly the plain 32-bit value `D0`/`D1` already hold,
// no different from any other address-arithmetic LVO here.

const IN_CLASSA_NET: u32 = 0xFF00_0000;
const IN_CLASSA_NSHIFT: u32 = 24;
const IN_CLASSA_HOST: u32 = 0x00FF_FFFF;
const IN_CLASSB_NET: u32 = 0xFFFF_0000;
const IN_CLASSB_NSHIFT: u32 = 16;
const IN_CLASSB_HOST: u32 = 0x0000_FFFF;
const IN_CLASSC_NET: u32 = 0xFFFF_FF00;
const IN_CLASSC_NSHIFT: u32 = 8;
const IN_CLASSC_HOST: u32 = 0x0000_00FF;

fn is_classa(addr: u32) -> bool {
    addr & 0x8000_0000 == 0
}
fn is_classb(addr: u32) -> bool {
    addr & 0xC000_0000 == 0x8000_0000
}

/// `Inet_LnaOf(in)`. `D0` = the host (local network address) portion of
/// `in`, per whichever class (A/B/C) `in` falls into.
fn inet_lnaof_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.data_register(DataRegister(0));
    let host = if is_classa(addr) {
        addr & IN_CLASSA_HOST
    } else if is_classb(addr) {
        addr & IN_CLASSB_HOST
    } else {
        addr & IN_CLASSC_HOST
    };
    ctx.cpu.set_data_register(DataRegister(0), host);
    Ok(())
}

/// `Inet_NetOf(in)`. `D0` = the network portion of `in`, per whichever
/// class (A/B/C) `in` falls into.
fn inet_netof_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr = ctx.cpu.data_register(DataRegister(0));
    let net = if is_classa(addr) {
        (addr & IN_CLASSA_NET) >> IN_CLASSA_NSHIFT
    } else if is_classb(addr) {
        (addr & IN_CLASSB_NET) >> IN_CLASSB_NSHIFT
    } else {
        (addr & IN_CLASSC_NET) >> IN_CLASSC_NSHIFT
    };
    ctx.cpu.set_data_register(DataRegister(0), net);
    Ok(())
}

/// `Inet_MakeAddr(net, host)`. `D0` = the combined address, choosing
/// class A/B/C shape by `net`'s own magnitude (real 4.3BSD
/// `inet_makeaddr`'s documented rule -- not `host`'s), matching
/// [`inet_netof_handler`]/[`inet_lnaof_handler`]'s own split the other
/// way, confirmed round-tripping against `bsdsocktest`'s own test.
fn inet_makeaddr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let net = ctx.cpu.data_register(DataRegister(0));
    let host = ctx.cpu.data_register(DataRegister(1));
    let addr = if net < 128 {
        (net << IN_CLASSA_NSHIFT) | (host & IN_CLASSA_HOST)
    } else if net < 65536 {
        (net << IN_CLASSB_NSHIFT) | (host & IN_CLASSB_HOST)
    } else if net < 16_777_216 {
        (net << IN_CLASSC_NSHIFT) | (host & IN_CLASSC_HOST)
    } else {
        net
    };
    ctx.cpu.set_data_register(DataRegister(0), addr);
    Ok(())
}

// --- inet_aton/inet_pton/inet_ntop: the text parsers and formatters are
// ports of AmiNetXDuo's (src/bsdsocket/inet.c, src/config/config_text.c
// and config_text6.c), so the same text is an address in both libraries.

/// The byte at `i` of a guest string read without its NUL, or `0` past
/// its end, so the parsers below can look ahead as C does.
fn byte_at(s: &[u8], i: usize) -> u8 {
    s.get(i).copied().unwrap_or(0)
}

/// The 4.3BSD parser behind `inet_addr()`, `inet_aton()` and
/// `inet_network()` (AmiNetXDuo's `bsd_inet_parse()`): up to four
/// dot-separated parts, each decimal, octal (leading `0`) or hexadecimal
/// (leading `0x`), with the number of parts and the parts themselves. All
/// but the last part must fit a byte, and the last the bytes the others
/// leave (32, 24, 16 or 8 bits for one to four parts). `None` for anything
/// malformed, a value past 32 bits included.
fn parse_inet_parts(s: &[u8]) -> Option<(usize, [u32; 4])> {
    let mut parts = [0u32; 4];
    let mut n = 0;
    let mut i = 0;
    loop {
        let mut value: u32 = 0;
        let mut base = 10;
        let mut digits = 0;
        if byte_at(s, i) == b'0' {
            i += 1;
            digits += 1;
            if matches!(byte_at(s, i), b'x' | b'X') {
                i += 1;
                base = 16;
                digits = 0;
            } else {
                base = 8;
            }
        }
        while let Some(digit) = char::from(byte_at(s, i)).to_digit(base.max(10)) {
            if digit >= base {
                break;
            }
            // A one-part address may use all 32 bits, but not wrap them.
            value = value.checked_mul(base)?.checked_add(digit)?;
            digits += 1;
            i += 1;
        }
        if digits == 0 || n >= 4 {
            return None;
        }
        parts[n] = value;
        n += 1;
        if byte_at(s, i) != b'.' {
            break;
        }
        i += 1;
    }
    if byte_at(s, i) != 0 || parts[n - 1] > u32::MAX >> ((n - 1) * 8) {
        return None;
    }
    if parts[..n - 1].iter().any(|&part| part > 0xFF) {
        return None;
    }
    Some((n, parts))
}

/// The address `inet_addr()` and `inet_aton()` read (see
/// [`parse_inet_parts`]): in the `a`, `a.b` and `a.b.c` short forms the
/// last part fills the remaining bytes.
fn parse_inet_aton(s: &[u8]) -> Option<u32> {
    let (n, parts) = parse_inet_parts(s)?;
    let mut packed = parts[n - 1];
    for (k, &part) in parts[..n - 1].iter().enumerate() {
        packed |= part << (24 - k * 8);
    }
    Some(packed)
}

/// The network number `inet_network()` reads (AmiNetXDuo's
/// `bsd_inet_network()`): each part is one byte of it, packed left to right
/// and right-aligned, so `"192.168.1"` is `0x00C0A801`, where
/// [`parse_inet_aton`] reads an address with a zero host part. A part past
/// a byte is no network number, though the last may be bigger as an address.
fn parse_inet_network(s: &[u8]) -> Option<u32> {
    let (n, parts) = parse_inet_parts(s)?;
    parts[..n].iter().try_fold(0u32, |net, &part| {
        (part <= 0xFF).then_some((net << 8) | part)
    })
}

/// `inet_pton(AF_INET)`'s parser (AmiNetXDuo's `bsd_inet_pton4()`):
/// exactly four decimal parts of 0..255, with no leading zeros, so that
/// `"0177.0.0.1"` isn't an address here rather than `127.0.0.1` as
/// [`parse_inet_aton`] reads it.
fn parse_inet_pton4(s: &[u8]) -> Option<u32> {
    let mut addr = 0u32;
    let mut i = 0;
    for part in 0..4 {
        if part > 0 {
            if byte_at(s, i) != b'.' {
                return None;
            }
            i += 1;
        }
        let start = i;
        let mut value = 0u32;
        while byte_at(s, i).is_ascii_digit() {
            if i - start == 3 {
                return None;
            }
            value = value * 10 + u32::from(byte_at(s, i) - b'0');
            i += 1;
        }
        let digits = i - start;
        if digits == 0 || value > 255 || (digits > 1 && byte_at(s, start) == b'0') {
            return None;
        }
        addr = (addr << 8) | value;
    }
    (byte_at(s, i) == 0).then_some(addr)
}

/// A strict dotted quad: four decimal parts of 0..255, blanks around it
/// allowed (AmiNetXDuo's `ami_config_parse_ip()`). What `getaddrinfo()`
/// takes as a numeric host, and the IPv4 tail of an IPv6 address.
fn parse_dotted_quad(s: &[u8]) -> Option<u32> {
    let mut i = 0;
    while matches!(byte_at(s, i), b' ' | b'\t') {
        i += 1;
    }
    if byte_at(s, i) == 0 {
        return None;
    }
    let mut parts = [0u8; 4];
    let mut count = 0;
    loop {
        let mut value = 0u32;
        let mut digits = 0;
        while byte_at(s, i).is_ascii_digit() {
            let digit = u32::from(byte_at(s, i) - b'0');
            if value > (255 - digit) / 10 {
                return None;
            }
            value = value * 10 + digit;
            digits += 1;
            i += 1;
        }
        if digits == 0 || count >= 4 {
            return None;
        }
        parts[count] = value as u8;
        count += 1;
        if byte_at(s, i) != b'.' {
            break;
        }
        i += 1;
    }
    while matches!(byte_at(s, i), b' ' | b'\t') {
        i += 1;
    }
    (byte_at(s, i) == 0 && count == 4).then(|| u32::from_be_bytes(parts))
}

/// `inet_pton(AF_INET6)`'s parser (AmiNetXDuo's `ami_config_parse_ip6()`
/// with no prefix output): the RFC 4291 2.2 text form, with blanks
/// around it allowed and an optional dotted-quad tail. A `%zone` or
/// `/prefix` suffix makes the text no address.
fn parse_inet_pton6(s: &[u8]) -> Option<[u8; 16]> {
    let ends = |c: u8| matches!(c, 0 | b'/' | b'%' | b' ' | b'\t');
    let mut group = [0u16; 8];
    let mut count = 0;
    // Where the groups "::" stands for go.
    let mut gap: Option<usize> = None;
    let mut i = 0;
    while matches!(byte_at(s, i), b' ' | b'\t') {
        i += 1;
    }
    if byte_at(s, i) == b':' {
        if byte_at(s, i + 1) != b':' {
            return None;
        }
        gap = Some(0);
        i += 2;
    }
    while !ends(byte_at(s, i)) {
        // A '.' before the next ':' starts a dotted quad, which fills the
        // last two groups and ends the address.
        let mut look = i;
        while !ends(byte_at(s, look)) && !matches!(byte_at(s, look), b':' | b'.') {
            look += 1;
        }
        if byte_at(s, look) == b'.' {
            let mut end = i;
            while !ends(byte_at(s, end)) {
                end += 1;
            }
            if end - i > 15 || count + 2 > 8 {
                return None;
            }
            let v4 = parse_dotted_quad(&s[i..end])?;
            group[count] = (v4 >> 16) as u16;
            group[count + 1] = v4 as u16;
            count += 2;
            i = end;
            break;
        }
        let mut value = 0u16;
        let mut digits = 0;
        while let Some(digit) = char::from(byte_at(s, i)).to_digit(16) {
            if digits == 4 {
                return None;
            }
            value = (value << 4) | digit as u16;
            digits += 1;
            i += 1;
        }
        if digits == 0 || count == 8 {
            return None;
        }
        group[count] = value;
        count += 1;
        if byte_at(s, i) != b':' {
            break;
        }
        i += 1;
        if byte_at(s, i) == b':' {
            if gap.is_some() {
                return None;
            }
            gap = Some(count);
            i += 1;
            if ends(byte_at(s, i)) {
                break;
            }
        } else if ends(byte_at(s, i)) {
            return None;
        }
    }
    while matches!(byte_at(s, i), b' ' | b'\t') {
        i += 1;
    }
    if byte_at(s, i) != 0 {
        return None;
    }
    match gap {
        None if count != 8 => return None,
        None => {}
        // "::" stands for at least one group.
        Some(_) if count == 8 => return None,
        Some(gap) => {
            let shift = 8 - count;
            for k in (gap..count).rev() {
                group[k + shift] = group[k];
            }
            group[gap..gap + shift].fill(0);
        }
    }
    let mut addr = [0u8; 16];
    for (k, g) in group.iter().enumerate() {
        addr[2 * k..2 * k + 2].copy_from_slice(&g.to_be_bytes());
    }
    Some(addr)
}

/// An IPv6 address in RFC 5952 text, as AmiNetXDuo's `ami_format_ip6()`
/// writes it: lowercase hex, the longest run of two or more zero groups
/// (the leftmost on a tie) written `::`, and a dotted-quad tail for the
/// IPv4-mapped and IPv4-compatible forms, as other stacks write them.
fn format_inet6(addr: &[u8; 16]) -> String {
    let group: [u16; 8] =
        std::array::from_fn(|k| u16::from_be_bytes([addr[2 * k], addr[2 * k + 1]]));
    let mut best: Option<(usize, usize)> = None;
    let mut run_at = None;
    for (k, &g) in group.iter().enumerate() {
        if g != 0 {
            run_at = None;
            continue;
        }
        let at = *run_at.get_or_insert(k);
        if best.is_none_or(|(_, len)| k + 1 - at > len) {
            best = Some((at, k + 1 - at));
        }
    }
    let best = best.filter(|&(_, len)| len >= 2);

    let mut text = String::new();
    for (k, &g) in group.iter().enumerate() {
        if let Some((at, len)) = best
            && (at..at + len).contains(&k)
        {
            if k == at {
                text.push(':');
            }
            continue;
        }
        if k != 0 {
            text.push(':');
        }
        if k == 6
            && let Some((0, len)) = best
            && (len == 6 || (len == 5 && group[5] == 0xFFFF))
        {
            text.push_str(&Ipv4Addr::new(addr[12], addr[13], addr[14], addr[15]).to_string());
            break;
        }
        text.push_str(&format!("{g:x}"));
    }
    if let Some((at, len)) = best
        && at + len == 8
    {
        text.push(':');
    }
    text
}

/// `inet_aton(cp, addr)`. `D0` = `1` with the address stored at `addr`
/// (if not `NULL`), or `0` if `cp` is no address in
/// [`parse_inet_aton`]'s 4.3BSD forms. Sets no `Errno()`.
fn inet_aton_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let cp_ptr = ctx.cpu.address_register(AddressRegister(0));
    let addr_ptr = ctx.cpu.address_register(AddressRegister(1));
    let parsed = if cp_ptr == 0 {
        None
    } else {
        parse_inet_aton(&crate::guestmem::read_c_string(ctx.mem, cp_ptr))
    };
    let Some(addr) = parsed else {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    if addr_ptr != 0 {
        ctx.mem.write_u32(addr_ptr, addr);
    }
    ctx.cpu.set_data_register(DataRegister(0), 1);
    Ok(())
}

/// `inet_ntop(af, src, dst, size)`. `D0` = `dst` holding the text form
/// of the `AF_INET` or `AF_INET6` address at `src`, or `NULL` with
/// `Errno()` set: `EFAULT` for a `NULL` `src` or `dst`, `EAFNOSUPPORT`
/// for another family, `ENOSPC` if the text and its NUL don't fit in
/// `size` bytes. `AF_INET6` works although the sockets are IPv4 only:
/// it is a conversion, as in AmiNetXDuo's IPv6 build.
fn inet_ntop_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let af = ctx.cpu.data_register(DataRegister(0)) as i32;
    let src = ctx.cpu.address_register(AddressRegister(0));
    let dst = ctx.cpu.address_register(AddressRegister(1));
    let size = ctx.cpu.data_register(DataRegister(1)) as i32;

    let fail = |ctx: &mut HandlerContext<'_, C>, code: i32| {
        ctx.bsdsocket.set_errno(ctx.mem, code);
        ctx.cpu.set_data_register(DataRegister(0), 0);
    };

    if src == 0 || dst == 0 {
        fail(ctx, EFAULT);
        return Ok(());
    }
    let text = match af {
        AF_INET => Ipv4Addr::from(ctx.mem.read_u32(src)).to_string(),
        AF_INET6 | AF_INET6_23 => {
            let addr: [u8; 16] =
                std::array::from_fn(|k| ctx.mem.read_u8(src.wrapping_add(k as u32)));
            format_inet6(&addr)
        }
        _ => {
            fail(ctx, EAFNOSUPPORT);
            return Ok(());
        }
    };
    if size <= text.len() as i32 {
        fail(ctx, ENOSPC);
        return Ok(());
    }
    crate::guestmem::write_c_string(ctx.mem, dst, text.as_bytes());
    ctx.cpu.set_data_register(DataRegister(0), dst);
    Ok(())
}

/// `inet_pton(af, src, dst)`. `D0` = `1` with the address stored at
/// `dst` (4 bytes for `AF_INET`, 16 for `AF_INET6`), `0` if `src` is no
/// address of that family, or `-1` with `Errno()` set: `EAFNOSUPPORT`
/// for another family, `EFAULT` for a `NULL` `src` or `dst`.
fn inet_pton_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let af = ctx.cpu.data_register(DataRegister(0)) as i32;
    let src = ctx.cpu.address_register(AddressRegister(0));
    let dst = ctx.cpu.address_register(AddressRegister(1));

    let fail = |ctx: &mut HandlerContext<'_, C>, code: i32| {
        ctx.bsdsocket.set_errno(ctx.mem, code);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    };

    if !matches!(af, AF_INET | AF_INET6 | AF_INET6_23) {
        fail(ctx, EAFNOSUPPORT);
        return Ok(());
    }
    if src == 0 || dst == 0 {
        fail(ctx, EFAULT);
        return Ok(());
    }
    let text = crate::guestmem::read_c_string(ctx.mem, src);
    let parsed = if af == AF_INET {
        parse_inet_pton4(&text).map(|addr| addr.to_be_bytes().to_vec())
    } else {
        parse_inet_pton6(&text).map(|addr| addr.to_vec())
    };
    let Some(bytes) = parsed else {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    for (k, &b) in bytes.iter().enumerate() {
        ctx.mem.write_u8(dst.wrapping_add(k as u32), b);
    }
    ctx.cpu.set_data_register(DataRegister(0), 1);
    Ok(())
}

/// Shared `struct hostent` builder for [`gethostbyname_handler`] and
/// [`gethostbyaddr_handler`]'s identical result shape (one name, no
/// aliases, one or more `AF_INET` addresses): frees the *previous*
/// call's blocks first (either function's -- see
/// [`BsdSocketState::hostent_allocs`]' doc, which now covers both),
/// allocates a fresh `h_name`/`h_aliases` (empty)/`h_addr_list`/
/// `hostent`, and records the new allocations for the next call (from
/// either function) to free.
fn build_hostent<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name_bytes: &[u8],
    addrs: &[Ipv4Addr],
    lvo: i32,
    handler_name: &str,
) -> Result<u32, DispatchError> {
    for addr in std::mem::take(&mut ctx.bsdsocket.hostent_allocs) {
        let _ = ctx.heap.free(addr);
    }

    let mut allocs = Vec::new();
    let mut alloc = |ctx: &mut HandlerContext<'_, C>, size: u32| -> Result<u32, DispatchError> {
        let addr = ctx.heap.alloc(&mut *ctx.mem, size.max(4)).map_err(|e| {
            DispatchError::HandlerFailed {
                library: "bsdsocket.library".to_string(),
                lvo,
                handler_name: handler_name.to_string(),
                message: format!("{handler_name}: guest heap allocation failed: {e}"),
            }
        })?;
        allocs.push(addr);
        Ok(addr)
    };

    let name_buf = alloc(ctx, name_bytes.len() as u32 + 1)?;
    crate::guestmem::write_c_string(ctx.mem, name_buf, name_bytes);

    let aliases_arr = alloc(ctx, 4)?; // just a NULL terminator: no alias data available
    ctx.mem.write_u32(aliases_arr, 0);

    let mut addr_block_addrs = Vec::with_capacity(addrs.len());
    for ip in addrs {
        let block = alloc(ctx, 4)?;
        ctx.mem.write_u32(block, u32::from(*ip));
        addr_block_addrs.push(block);
    }

    let addr_list_arr = alloc(ctx, (addrs.len() as u32 + 1) * 4)?;
    for (i, &block) in addr_block_addrs.iter().enumerate() {
        ctx.mem
            .write_u32(addr_list_arr.wrapping_add(i as u32 * 4), block);
    }
    ctx.mem.write_u32(
        addr_list_arr.wrapping_add(addr_block_addrs.len() as u32 * 4),
        0,
    );

    let hostent = alloc(ctx, 20)?;
    ctx.mem.write_u32(hostent, name_buf); // h_name
    ctx.mem.write_u32(hostent.wrapping_add(4), aliases_arr); // h_aliases
    ctx.mem.write_u32(hostent.wrapping_add(8), AF_INET as u32); // h_addrtype
    ctx.mem.write_u32(hostent.wrapping_add(12), 4); // h_length
    ctx.mem.write_u32(hostent.wrapping_add(16), addr_list_arr); // h_addr_list

    ctx.bsdsocket.hostent_allocs = allocs;
    Ok(hostent)
}

/// The names of the host table a stack with only its loopback interface
/// has: AmiNetXDuo's default, `127.0.0.1 localhost loopback`.
const LOOPBACK_HOST_NAMES: [&str; 2] = ["localhost", "loopback"];

/// What [`NetAccess::Loopback`] resolves `name` to: a numeric address as
/// it is, with no official name of its own, or a name of the loopback
/// host table, whose official name is `localhost`. Any other name fails
/// with `TRY_AGAIN`, as there is no name server to ask.
fn loopback_host_by_name(name: &str) -> Result<(Option<&'static str>, Ipv4Addr), i32> {
    if let Ok(addr) = name.parse::<Ipv4Addr>() {
        return Ok((None, addr));
    }
    if LOOPBACK_HOST_NAMES
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name))
    {
        return Ok((Some(LOOPBACK_HOST_NAMES[0]), Ipv4Addr::LOCALHOST));
    }
    Err(TRY_AGAIN)
}

/// What `gethostbyname()` and `gethostbyname_r()` make of `name`: its
/// official name and its addresses, or the `h_errno` code of the failure.
/// An empty name is `HOST_NOT_FOUND`; a numeric address (in the 4.3BSD
/// forms of [`parse_inet_aton`], as AmiNetXDuo's `bsd_resolve_name()`
/// tries first) is its own answer, named as it was given. With
/// [`NetAccess::Loopback`] anything else comes from the loopback host table
/// ([`loopback_host_by_name`]); otherwise it is a real, blocking lookup
/// through the host's resolver (see the module docs).
fn lookup_host_by_name(
    access: NetAccess,
    name_bytes: &[u8],
) -> Result<(Vec<u8>, Vec<Ipv4Addr>), i32> {
    if name_bytes.is_empty() {
        return Err(HOST_NOT_FOUND);
    }
    if let Some(addr) = parse_inet_aton(name_bytes) {
        return Ok((name_bytes.to_vec(), vec![Ipv4Addr::from(addr)]));
    }
    let name = String::from_utf8_lossy(name_bytes).into_owned();
    if access == NetAccess::Loopback {
        let (official, addr) = loopback_host_by_name(&name)?;
        let official = official.map_or_else(|| name_bytes.to_vec(), |n| n.as_bytes().to_vec());
        return Ok((official, vec![addr]));
    }
    let addrs: Vec<Ipv4Addr> = match (name.as_str(), 0u16).to_socket_addrs() {
        Ok(iter) => iter
            .filter_map(|sa| match sa {
                std::net::SocketAddr::V4(v4) => Some(*v4.ip()),
                std::net::SocketAddr::V6(_) => None,
            })
            .take(8)
            .collect(),
        Err(_) => Vec::new(),
    };
    if addrs.is_empty() {
        return Err(HOST_NOT_FOUND);
    }
    Ok((name_bytes.to_vec(), addrs))
}

/// The `struct in_addr` at `ptr`, read a byte at a time: the pointer is
/// the program's, and may point into a character buffer.
fn read_in_addr(mem: &dyn AddressSpace, ptr: u32) -> Ipv4Addr {
    Ipv4Addr::from(std::array::from_fn::<u8, 4, _>(|k| {
        mem.read_u8(ptr.wrapping_add(k as u32))
    }))
}

/// The NUL-terminated string at `ptr`, empty for a `NULL` pointer.
fn guest_name_or_empty(mem: &dyn AddressSpace, ptr: u32) -> Vec<u8> {
    if ptr == 0 {
        Vec::new()
    } else {
        crate::guestmem::read_c_string(mem, ptr)
    }
}

/// `gethostbyname(name)`. `D0` = a `struct hostent*` (`AF_INET` results
/// only), or `NULL` with `Errno()` set to a `<netdb.h>` `h_errno` code
/// (`HOST_NOT_FOUND`/`TRY_AGAIN`) -- see the module docs' "DNS" section
/// for the resolution mechanism, the error-reporting quirk, and the
/// reused-buffer lifetime. The lookup itself is
/// [`lookup_host_by_name`].
fn gethostbyname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let name_bytes = guest_name_or_empty(ctx.mem, name_ptr);

    match lookup_host_by_name(ctx.bsdsocket.access, &name_bytes) {
        Ok((official, addrs)) => {
            let hostent = build_hostent(ctx, &official, &addrs, -210, "gethostbyname")?;
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), hostent);
        }
        // A real gethostbyname failure reports through h_errno, not the
        // ordinary errno channel -- see BsdSocketState::set_herrno's doc.
        Err(code) => {
            ctx.bsdsocket.set_herrno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// The name `gethostbyaddr()` and `gethostbyaddr_r()` find for `addr`, or
/// the `h_errno` code of the failure. With [`NetAccess::Loopback`], only the
/// loopback host table's `127.0.0.1` has one: anything else would need a
/// name server, and is `TRY_AGAIN`.
///
/// Otherwise a real, blocking reverse-DNS (PTR) lookup via the host's own
/// resolver -- `std::net` has no portable reverse-DNS primitive (the
/// same wall Copperline's own `hostsocket-plugin` hit for its
/// `gethostbyaddr`, see that crate's module docs), but `libc::
/// getnameinfo` (POSIX, already available via the `libc` dependency) is
/// exactly the real OS resolver call every real reverse-DNS client
/// (including AmigaOS's own bsdsocket.library, on real hardware) is
/// built on, so this is no less "real" than `gethostbyname`'s own
/// `ToSocketAddrs`-based forward lookup -- just a different libc entry
/// point for the reverse direction. `NI_NAMEREQD` is passed so a
/// address with no PTR record fails outright instead of `getnameinfo`
/// silently falling back to the numeric address string as if it were a
/// resolved name.
fn lookup_host_by_addr(access: NetAccess, addr: Ipv4Addr) -> Result<Vec<u8>, i32> {
    if access == NetAccess::Loopback {
        return if addr == Ipv4Addr::LOCALHOST {
            Ok(LOOPBACK_HOST_NAMES[0].as_bytes().to_vec())
        } else {
            Err(TRY_AGAIN)
        };
    }
    #[cfg(unix)]
    {
        let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        sa.sin_addr.s_addr = u32::from(addr).to_be();
        let mut host_buf = [0 as libc::c_char; libc::NI_MAXHOST as usize];
        let rc = unsafe {
            libc::getnameinfo(
                (&raw const sa).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                host_buf.as_mut_ptr(),
                host_buf.len() as libc::socklen_t,
                std::ptr::null_mut(),
                0,
                libc::NI_NAMEREQD,
            )
        };
        if rc != 0 {
            return Err(HOST_NOT_FOUND);
        }
        Ok(unsafe { std::ffi::CStr::from_ptr(host_buf.as_ptr()) }
            .to_bytes()
            .to_vec())
    }
    // This runtime's own Windows support is unverified at runtime (see the
    // module docs' "WaitSelect" section for the same caveat on that LVO), so
    // there it honestly reports `HOST_NOT_FOUND` rather than guessing at a
    // `GetNameInfo`-based implementation nobody has run.
    #[cfg(not(unix))]
    {
        let _ = addr;
        Err(HOST_NOT_FOUND)
    }
}

/// `gethostbyaddr(addr, len, type)`. `D0` = a `struct hostent*` (same
/// shape as [`gethostbyname_handler`]'s, single-address, no aliases),
/// or `NULL` with `Errno()` set to a `<netdb.h>` `h_errno` code
/// (`HOST_NOT_FOUND`) -- same error-reporting channel and shared result
/// buffer as `gethostbyname` (see [`BsdSocketState::hostent_allocs`]).
/// `addr` (`A0`) is a real `struct in_addr*` (4 raw address bytes, *not*
/// a string -- unlike `inet_addr`'s `STRPTR`), `len` (`D0`) must be `4`,
/// `type` (`D1`) must be `AF_INET`; anything else fails with
/// `HOST_NOT_FOUND`, matching `gethostbyname`'s own "nothing resolved"
/// outcome for an equally nonsensical request. The lookup itself is
/// [`lookup_host_by_addr`].
fn gethostbyaddr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr_ptr = ctx.cpu.address_register(AddressRegister(0));
    let len = ctx.cpu.data_register(DataRegister(0)) as i32;
    let type_ = ctx.cpu.data_register(DataRegister(1)) as i32;

    let fail = |ctx: &mut HandlerContext<'_, C>, code: i32| {
        ctx.bsdsocket.set_herrno(ctx.mem, code);
        ctx.cpu.set_data_register(DataRegister(0), 0);
    };

    if type_ != AF_INET || len < 4 || addr_ptr == 0 {
        fail(ctx, HOST_NOT_FOUND);
        return Ok(());
    }
    let orig_addr = read_in_addr(ctx.mem, addr_ptr);

    match lookup_host_by_addr(ctx.bsdsocket.access, orig_addr) {
        Ok(name) => {
            let hostent = build_hostent(ctx, &name, &[orig_addr], -216, "gethostbyaddr")?;
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), hostent);
        }
        Err(code) => fail(ctx, code),
    }
    Ok(())
}

/// Packs a `struct hostent` into the caller's `buf` for
/// `gethostbyname_r()` and `gethostbyaddr_r()`, as AmiNetXDuo's
/// `bsd_hostent_pack()` does, and returns `hp`, or `0` with `*he` (if `he`
/// isn't `NULL`) and `Errno()` set: `NETDB_INTERNAL` and `EFAULT` for a
/// `NULL` `hp` or `buf`, `NETDB_INTERNAL` and `ERANGE` if `buflen` can't
/// hold the answer. The buffer is stepped up to a longword boundary first,
/// the slack counted against `buflen`, and holds: the address list (one
/// pointer per address and a `NULL`), the alias list (just a `NULL`), the
/// addresses, then the name. `h_addr_list[0]` points at the first address.
fn pack_hostent_r<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    (hp, buf, buflen, he): (u32, u32, u32, u32),
    name: &[u8],
    addrs: &[Ipv4Addr],
) -> u32 {
    let fail = |ctx: &mut HandlerContext<'_, C>, errno: i32| {
        if he != 0 {
            ctx.mem.write_u32(he, NETDB_INTERNAL as u32);
        }
        ctx.bsdsocket.set_errno(ctx.mem, errno);
        0
    };
    if hp == 0 || buf == 0 {
        return fail(ctx, EFAULT);
    }
    let slack = buf.wrapping_neg() & 3;
    let n = addrs.len() as u64;
    let need = u64::from(slack) + (n + 1) * 4 + 4 + n * 4 + name.len() as u64 + 1;
    if u64::from(buflen) < need {
        return fail(ctx, ERANGE);
    }

    // The pointers are the program's: wrap rather than overflow.
    let addr_list = buf.wrapping_add(slack);
    let aliases = addr_list.wrapping_add((n as u32 + 1) * 4);
    let address = aliases.wrapping_add(4);
    let name_at = address.wrapping_add(n as u32 * 4);
    for (i, ip) in addrs.iter().enumerate() {
        let at = address.wrapping_add(i as u32 * 4);
        ctx.mem.write_u32(at, u32::from(*ip));
        ctx.mem.write_u32(addr_list.wrapping_add(i as u32 * 4), at);
    }
    ctx.mem.write_u32(addr_list.wrapping_add(n as u32 * 4), 0);
    ctx.mem.write_u32(aliases, 0);
    crate::guestmem::write_c_string(ctx.mem, name_at, name);

    ctx.mem.write_u32(hp, name_at); // h_name
    ctx.mem.write_u32(hp.wrapping_add(4), aliases); // h_aliases
    ctx.mem.write_u32(hp.wrapping_add(8), AF_INET as u32); // h_addrtype
    ctx.mem.write_u32(hp.wrapping_add(12), 4); // h_length
    ctx.mem.write_u32(hp.wrapping_add(16), addr_list); // h_addr_list
    if he != 0 {
        ctx.mem.write_u32(he, NETDB_SUCCESS as u32);
    }
    hp
}

/// `gethostbyname_r(name, hp, buf, buflen, he)`: [`gethostbyname_handler`]'s
/// lookup, with the answer in the caller's `hp` and `buf` and the `h_errno`
/// code in `*he`, so that tasks don't share the library's one result
/// ([`pack_hostent_r`]). `name` is `A0`, `hp` `A1`, `buf` `A2`, `buflen`
/// `D0`, `he` `A3`. `D0` = `hp`, or `NULL` with `*he` set. The lookup comes
/// first: a `NULL` `hp` is only noticed for a name that resolves, as in
/// AmiNetXDuo. The library's own `h_errno` is not touched.
fn gethostbyname_r_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let hp = ctx.cpu.address_register(AddressRegister(1));
    let buf = ctx.cpu.address_register(AddressRegister(2));
    let buflen = ctx.cpu.data_register(DataRegister(0));
    let he = ctx.cpu.address_register(AddressRegister(3));
    let name_bytes = guest_name_or_empty(ctx.mem, name_ptr);

    let result = match lookup_host_by_name(ctx.bsdsocket.access, &name_bytes) {
        Ok((official, addrs)) => pack_hostent_r(ctx, (hp, buf, buflen, he), &official, &addrs),
        Err(code) => {
            if he != 0 {
                ctx.mem.write_u32(he, code as u32);
            }
            0
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `gethostbyaddr_r(addr, len, type, hp, buf, buflen, he)`:
/// [`gethostbyaddr_handler`]'s lookup into the caller's buffer, as
/// [`gethostbyname_r_handler`] does. `addr` is `A0`, `len` `D0`, `type`
/// `D1`, `hp` `A1`, `buf` `A2`, `buflen` `D2`, `he` `A3`. As in
/// AmiNetXDuo, anything but a 4-byte `AF_INET` address (or a `NULL`
/// `addr`) is `NO_RECOVERY` in `*he` with `Errno()` `EAFNOSUPPORT`.
fn gethostbyaddr_r_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let addr_ptr = ctx.cpu.address_register(AddressRegister(0));
    let len = ctx.cpu.data_register(DataRegister(0)) as i32;
    let type_ = ctx.cpu.data_register(DataRegister(1)) as i32;
    let hp = ctx.cpu.address_register(AddressRegister(1));
    let buf = ctx.cpu.address_register(AddressRegister(2));
    let buflen = ctx.cpu.data_register(DataRegister(2));
    let he = ctx.cpu.address_register(AddressRegister(3));

    let result = if type_ != AF_INET || len != 4 || addr_ptr == 0 {
        if he != 0 {
            ctx.mem.write_u32(he, NO_RECOVERY as u32);
        }
        ctx.bsdsocket.set_errno(ctx.mem, EAFNOSUPPORT);
        0
    } else {
        let addr = read_in_addr(ctx.mem, addr_ptr);
        match lookup_host_by_addr(ctx.bsdsocket.access, addr) {
            Ok(name) => pack_hostent_r(ctx, (hp, buf, buflen, he), &name, &[addr]),
            Err(code) => {
                if he != 0 {
                    ctx.mem.write_u32(he, code as u32);
                }
                0
            }
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `getnetbyname(name)`/`getnetbyaddr(net, type)`. `D0` = always `NULL`
/// -- registered (so a caller that unconditionally tries either doesn't
/// crash the whole run on an unhandled-call trap) but not backed by a
/// real network-name database lookup. Real `libc` exposes `getnetbyname`
/// /`getnetbyaddr` (the `/etc/networks` database), but they're
/// deliberately not wired up here: `/etc/networks` is rarely populated
/// on a modern host (this project's own dev machine has no meaningful
/// entries beyond `localnet`), so a real lookup would mostly report
/// "not found" anyway and add libc surface for a database no real
/// corpus binary or conformance test actually depends on having
/// populated -- an honest `NULL`, matching the "genuinely not found"
/// outcome a caller must already handle, without pretending to search
/// something this runtime can't meaningfully back. `getnetbyname`'s own
/// real host counterpart could be added later if a real target needs
/// it (matching [`getservbyname_handler`]'s own real-libc pattern), but
/// nothing in this codebase's corpus has yet.
fn getnetbyname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// See [`getnetbyname_handler`]'s doc.
fn getnetbyaddr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// Builds the `NULL`-terminated `char *` array of `aliases` (each a guest
/// string) with `alloc`, the allocator of [`build_servent`] and
/// [`build_protoent`] that records the blocks to free at the next call, and
/// returns its address. An empty list is a bare `NULL`: callers walk the
/// aliases without checking for `NULL` first.
fn build_alias_list<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    alloc: &mut impl FnMut(&mut HandlerContext<'_, C>, u32) -> Result<u32, DispatchError>,
    aliases: &[&[u8]],
) -> Result<u32, DispatchError> {
    let mut strings = Vec::with_capacity(aliases.len());
    for alias in aliases {
        let at = alloc(ctx, alias.len() as u32 + 1)?;
        crate::guestmem::write_c_string(ctx.mem, at, alias);
        strings.push(at);
    }
    let list = alloc(ctx, (strings.len() as u32 + 1) * 4)?;
    for (i, &at) in strings.iter().enumerate() {
        ctx.mem.write_u32(list.wrapping_add(i as u32 * 4), at);
    }
    ctx.mem
        .write_u32(list.wrapping_add(strings.len() as u32 * 4), 0);
    Ok(list)
}

/// Shared `struct servent` builder for [`getservbyname_handler`]/
/// [`getservbyport_handler`] -- same "free the previous call's blocks,
/// build a fresh result" pattern as [`build_hostent`], separate result
/// buffer (see [`BsdSocketState::servent_allocs`]). `s_aliases` is
/// always a bare `NULL` terminator: the real host `getservbyname`/
/// `getservbyport` calls this wraps do return an alias list, but no
/// real corpus binary or conformance test reads it (matching
/// `build_hostent`'s own "no alias data available" `h_aliases`), so
/// it's not copied across. `port` is the *plain* (host-endianness- and
/// libc-transform-independent) port number, e.g. `80` for HTTP -- see
/// [`getservbyname_handler`]'s doc for why callers must decode the raw
/// host `libc::servent::s_port` value before passing it here, not pass
/// it through untouched.
fn build_servent<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name_bytes: &[u8],
    aliases: &[&[u8]],
    port: u16,
    proto_bytes: &[u8],
    lvo: i32,
    handler_name: &str,
) -> Result<u32, DispatchError> {
    for addr in std::mem::take(&mut ctx.bsdsocket.servent_allocs) {
        let _ = ctx.heap.free(addr);
    }
    let mut allocs = Vec::new();
    let mut alloc = |ctx: &mut HandlerContext<'_, C>, size: u32| -> Result<u32, DispatchError> {
        let addr = ctx.heap.alloc(&mut *ctx.mem, size.max(4)).map_err(|e| {
            DispatchError::HandlerFailed {
                library: "bsdsocket.library".to_string(),
                lvo,
                handler_name: handler_name.to_string(),
                message: format!("{handler_name}: guest heap allocation failed: {e}"),
            }
        })?;
        allocs.push(addr);
        Ok(addr)
    };

    let name_buf = alloc(ctx, name_bytes.len() as u32 + 1)?;
    crate::guestmem::write_c_string(ctx.mem, name_buf, name_bytes);
    let aliases_arr = build_alias_list(ctx, &mut alloc, aliases)?;
    let proto_buf = alloc(ctx, proto_bytes.len() as u32 + 1)?;
    crate::guestmem::write_c_string(ctx.mem, proto_buf, proto_bytes);

    let servent = alloc(ctx, 16)?;
    ctx.mem.write_u32(servent, name_buf); // s_name
    ctx.mem.write_u32(servent.wrapping_add(4), aliases_arr); // s_aliases
    ctx.mem.write_u32(servent.wrapping_add(8), port as u32); // s_port (plain value)
    ctx.mem.write_u32(servent.wrapping_add(12), proto_buf); // s_proto

    ctx.bsdsocket.servent_allocs = allocs;
    Ok(servent)
}

/// `getservbyname(name, proto)`. `D0` = a `struct servent*`, or `NULL`
/// if the host's own services database has no such entry (real,
/// documented "just returns NULL" contract -- no `h_errno`/`Errno()`
/// code is defined for this family of lookups). A real, blocking
/// lookup via the host's own `libc::getservbyname` -- the exact same
/// "trust the real OS resolver" posture `gethostbyname`/`gethostbyaddr`
/// already use, just a different libc entry point (the services
/// database, not DNS).
///
/// # `s_port`'s byte order
///
/// Real `libc::servent::s_port` holds the port in network byte order,
/// packed into a native-width `int` by ordinary C assignment (i.e. its
/// *numeric value*, not its raw memory bytes, equals what `htons()`
/// produced on the host) -- so on this project's little-endian
/// development host, `getservbyname("http", ...)`'s raw `s_port` is
/// `20480` (`0x5000`), not `80`. `m68k` is big-endian, so a real m68k
/// C compiler's `ntohs()` is a no-op there -- the guest just reads
/// `s_port`'s numeric value directly, so writing the *raw host* value
/// into guest memory would hand the guest `20480` instead of `80`.
/// `u16::from_be(raw_value as u16)` decodes the raw host value back to
/// the plain port number first (found the hard way: `bsdsocktest`'s
/// `getservbyname(): "http"/"tcp" -> port 80` test failing with the
/// wrong port, not a crash -- an easy bug to miss without a real
/// conformance run to catch it, since a synthetic same-host round-trip
/// test would have the identical mismatch on both sides and still
/// "pass").
#[cfg(unix)]
fn getservbyname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let proto_ptr = ctx.cpu.address_register(AddressRegister(1));
    let name_bytes = crate::guestmem::read_c_string(ctx.mem, name_ptr);
    let proto_bytes = crate::guestmem::read_c_string(ctx.mem, proto_ptr);
    let name_c = std::ffi::CString::new(name_bytes.clone()).unwrap_or_default();
    let proto_c = std::ffi::CString::new(proto_bytes.clone()).unwrap_or_default();

    let raw = unsafe { libc::getservbyname(name_c.as_ptr(), proto_c.as_ptr()) };
    if raw.is_null() {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let port = u16::from_be(unsafe { (*raw).s_port } as u16);
    let servent = build_servent(
        ctx,
        &name_bytes,
        &[],
        port,
        &proto_bytes,
        -234,
        "getservbyname",
    )?;
    ctx.cpu.set_data_register(DataRegister(0), servent);
    Ok(())
}

/// `getservbyport(port, proto)`. `D0` = a `struct servent*`, or `NULL`.
/// `port` (`D0`) arrives from the guest as a *plain* port number (see
/// [`getservbyname_handler`]'s doc: the guest's own `htons()` is a
/// no-op on big-endian `m68k`, so `bsdsocktest`'s `getservbyport(htons
/// (21), ...)` call hands this backend `21` directly, unchanged) --
/// `.to_be()` re-encodes it into the network-order-as-native-int
/// representation the *host's* `libc::getservbyport` itself expects
/// (the mirror-image conversion of `getservbyname_handler`'s own
/// `u16::from_be` on the way out). Same real, blocking host lookup
/// otherwise.
#[cfg(unix)]
fn getservbyport_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.data_register(DataRegister(0)) as u16;
    let host_port = port.to_be() as libc::c_int;
    let proto_ptr = ctx.cpu.address_register(AddressRegister(0));
    let proto_bytes = crate::guestmem::read_c_string(ctx.mem, proto_ptr);
    let proto_c = std::ffi::CString::new(proto_bytes.clone()).unwrap_or_default();

    let raw = unsafe { libc::getservbyport(host_port, proto_c.as_ptr()) };
    if raw.is_null() {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let (name_bytes, real_port) = unsafe {
        (
            std::ffi::CStr::from_ptr((*raw).s_name).to_bytes().to_vec(),
            u16::from_be((*raw).s_port as u16),
        )
    };
    let servent = build_servent(
        ctx,
        &name_bytes,
        &[],
        real_port,
        &proto_bytes,
        -240,
        "getservbyport",
    )?;
    ctx.cpu.set_data_register(DataRegister(0), servent);
    Ok(())
}

/// Shared `struct protoent` builder for [`getprotobyname_handler`]/
/// [`getprotobynumber_handler`] -- same pattern as [`build_servent`],
/// separate result buffer (see [`BsdSocketState::protoent_allocs`]).
fn build_protoent<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    name_bytes: &[u8],
    aliases: &[&[u8]],
    proto: i32,
    lvo: i32,
    handler_name: &str,
) -> Result<u32, DispatchError> {
    for addr in std::mem::take(&mut ctx.bsdsocket.protoent_allocs) {
        let _ = ctx.heap.free(addr);
    }
    let mut allocs = Vec::new();
    let mut alloc = |ctx: &mut HandlerContext<'_, C>, size: u32| -> Result<u32, DispatchError> {
        let addr = ctx.heap.alloc(&mut *ctx.mem, size.max(4)).map_err(|e| {
            DispatchError::HandlerFailed {
                library: "bsdsocket.library".to_string(),
                lvo,
                handler_name: handler_name.to_string(),
                message: format!("{handler_name}: guest heap allocation failed: {e}"),
            }
        })?;
        allocs.push(addr);
        Ok(addr)
    };

    let name_buf = alloc(ctx, name_bytes.len() as u32 + 1)?;
    crate::guestmem::write_c_string(ctx.mem, name_buf, name_bytes);
    let aliases_arr = build_alias_list(ctx, &mut alloc, aliases)?;

    let protoent = alloc(ctx, 12)?;
    ctx.mem.write_u32(protoent, name_buf); // p_name
    ctx.mem.write_u32(protoent.wrapping_add(4), aliases_arr); // p_aliases
    ctx.mem.write_u32(protoent.wrapping_add(8), proto as u32); // p_proto

    ctx.bsdsocket.protoent_allocs = allocs;
    Ok(protoent)
}

/// `getprotobyname(name)`. `D0` = a `struct protoent*`, or `NULL`. Same
/// real, blocking host lookup posture as [`getservbyname_handler`], via
/// `libc::getprotobyname`.
#[cfg(unix)]
fn getprotobyname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let name_bytes = crate::guestmem::read_c_string(ctx.mem, name_ptr);
    let name_c = std::ffi::CString::new(name_bytes.clone()).unwrap_or_default();

    let raw = unsafe { libc::getprotobyname(name_c.as_ptr()) };
    if raw.is_null() {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let proto = unsafe { (*raw).p_proto };
    let protoent = build_protoent(ctx, &name_bytes, &[], proto, -246, "getprotobyname")?;
    ctx.cpu.set_data_register(DataRegister(0), protoent);
    Ok(())
}

/// `getprotobynumber(proto)`. `D0` = a `struct protoent*`, or `NULL`.
/// Same real, blocking host lookup posture, via
/// `libc::getprotobynumber`.
#[cfg(unix)]
fn getprotobynumber_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let proto = ctx.cpu.data_register(DataRegister(0)) as libc::c_int;
    let raw = unsafe { libc::getprotobynumber(proto) };
    if raw.is_null() {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let name_bytes = unsafe { std::ffi::CStr::from_ptr((*raw).p_name).to_bytes().to_vec() };
    let protoent = build_protoent(ctx, &name_bytes, &[], proto, -252, "getprotobynumber")?;
    ctx.cpu.set_data_register(DataRegister(0), protoent);
    Ok(())
}

/// `getservent()`. `D0` = the next entry of the host's `services` database
/// as a `struct servent*` (the shared result of [`build_servent`], with its
/// aliases), or `NULL` at the end. The database is read when the first entry
/// is asked for ([`crate::netdb`]); `setservent()` rewinds it, `endservent()`
/// closes it.
fn getservent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    if ctx.bsdsocket.services.is_none() {
        ctx.bsdsocket.services = Some(crate::netdb::read_services());
    }
    let entry = ctx
        .bsdsocket
        .services
        .as_ref()
        .and_then(|db| db.get(ctx.bsdsocket.service_cursor))
        .cloned();
    let Some(entry) = entry else {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    ctx.bsdsocket.service_cursor += 1;
    let aliases: Vec<&[u8]> = entry.aliases.iter().map(|a| a.as_bytes()).collect();
    let servent = build_servent(
        ctx,
        entry.name.as_bytes(),
        &aliases,
        entry.port,
        entry.proto.as_bytes(),
        -588,
        "getservent",
    )?;
    ctx.cpu.set_data_register(DataRegister(0), servent);
    Ok(())
}

/// `setservent(stay_open)`: rewinds the `services` database. `stay_open`
/// (`D0`) is for a database file kept open between lookups; this one is read
/// whole, so it makes no difference.
fn setservent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.bsdsocket.service_cursor = 0;
    Ok(())
}

/// `endservent()`: closes the `services` database, so that the next
/// `getservent()` reads it again from the first entry.
fn endservent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.bsdsocket.service_cursor = 0;
    ctx.bsdsocket.services = None;
    Ok(())
}

/// `getprotoent()`: [`getservent_handler`] for the `protocols` database,
/// answering a `struct protoent*`.
fn getprotoent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    if ctx.bsdsocket.protocols.is_none() {
        ctx.bsdsocket.protocols = Some(crate::netdb::read_protocols());
    }
    let entry = ctx
        .bsdsocket
        .protocols
        .as_ref()
        .and_then(|db| db.get(ctx.bsdsocket.protocol_cursor))
        .cloned();
    let Some(entry) = entry else {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    ctx.bsdsocket.protocol_cursor += 1;
    let aliases: Vec<&[u8]> = entry.aliases.iter().map(|a| a.as_bytes()).collect();
    let protoent = build_protoent(
        ctx,
        entry.name.as_bytes(),
        &aliases,
        entry.number,
        -570,
        "getprotoent",
    )?;
    ctx.cpu.set_data_register(DataRegister(0), protoent);
    Ok(())
}

/// `setprotoent(stay_open)`: see [`setservent_handler`].
fn setprotoent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.bsdsocket.protocol_cursor = 0;
    Ok(())
}

/// `endprotoent()`: see [`endservent_handler`].
fn endprotoent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.bsdsocket.protocol_cursor = 0;
    ctx.bsdsocket.protocols = None;
    Ok(())
}

/// `getnetent()`. `D0` = `NULL`: the network database is empty, as
/// [`getnetbyname_handler`] and [`getnetbyaddr_handler`] already treat it
/// (`/etc/networks` is rarely populated on a modern host, and isn't read).
fn getnetent_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// `setnetent(stay_open)` and `endnetent()`: there is no position to move in
/// an empty database.
fn setnetent_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// Every interface the guest can ask about by name: `lo0` alone with
/// [`NetAccess::Loopback`], the host's interfaces that are up and have an
/// IPv4 address otherwise ([`crate::netif::host_interfaces`]).
fn guest_interfaces(access: NetAccess) -> Vec<crate::netif::NetInterface> {
    match access {
        NetAccess::Loopback => vec![crate::netif::loopback_interface()],
        NetAccess::Host => crate::netif::host_interfaces(),
    }
}

/// The interfaces `ObtainInterfaceList()` names: those of [`guest_interfaces`]
/// that are not loopback, as the list of AmiNetXDuo, whose source the call
/// follows, has the interfaces that were added to the stack, and `lo0` is not
/// added to it; it can still be asked about by name. So with only the loopback
/// interface the list is empty, "if no interfaces have been added yet" in the
/// autodoc's words.
fn listed_interfaces(access: NetAccess) -> Vec<crate::netif::NetInterface> {
    guest_interfaces(access)
        .into_iter()
        .filter(|i| i.address.octets()[0] != 127)
        .collect()
}

/// `ObtainInterfaceList()`. `D0` = a `struct List*` whose nodes have the
/// interfaces' names in `ln_Name`, or `NULL` with `Errno()` `ENOBUFS` if there
/// is no memory for it; an empty list if there are no interfaces
/// ([`listed_interfaces`]). One guest block holds the list (16 bytes), the
/// nodes (16 each) and the names (16 each, the longest a name can be), which
/// [`release_interface_list_handler`] frees.
fn obtain_interface_list_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let interfaces = listed_interfaces(ctx.bsdsocket.access);
    let n = interfaces.len() as u32;
    let Ok(list) = ctx.heap.alloc(&mut *ctx.mem, 16 + n * 16 + n * 16) else {
        ctx.bsdsocket.set_errno(ctx.mem, ENOBUFS);
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    let nodes = list + 16;
    let names = nodes + n * 16;
    // struct List: lh_Head, lh_Tail (always 0), lh_TailPred, lh_Type, pad.
    // An empty list's head points at its own lh_Tail and its tail-pred at its
    // own lh_Head.
    ctx.mem
        .write_u32(list, if n > 0 { nodes } else { list + 4 });
    ctx.mem.write_u32(list + 4, 0);
    ctx.mem
        .write_u32(list + 8, if n > 0 { nodes + (n - 1) * 16 } else { list });
    ctx.mem.write_u8(list + 12, 0); // NT_UNKNOWN
    ctx.mem.write_u8(list + 13, 0); // the pad byte
    for (i, interface) in interfaces.iter().enumerate() {
        let (i, node) = (i as u32, nodes + i as u32 * 16);
        let name = names + i * 16;
        // struct Node: ln_Succ, ln_Pred, ln_Type, ln_Pri, ln_Name.
        ctx.mem
            .write_u32(node, if i + 1 < n { node + 16 } else { list + 4 });
        ctx.mem
            .write_u32(node + 4, if i > 0 { node - 16 } else { list });
        ctx.mem.write_u8(node + 8, 0);
        ctx.mem.write_u8(node + 9, 0);
        ctx.mem.write_u32(node + 10, name);
        crate::guestmem::write_c_string(ctx.mem, name, interface.name.as_bytes());
    }
    ctx.bsdsocket.interface_lists.insert(list);
    ctx.cpu.set_data_register(DataRegister(0), list);
    Ok(())
}

/// `ReleaseInterfaceList(list)`, `list` in `A0`: frees a list
/// [`obtain_interface_list_handler`] made. `NULL`, and anything else that is
/// not such a list, does nothing.
fn release_interface_list_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let list = ctx.cpu.address_register(AddressRegister(0));
    if ctx.bsdsocket.interface_lists.remove(&list) {
        let _ = ctx.heap.free(list);
    }
    Ok(())
}

/// `QueryInterfaceTagList(name, tags)`, `name` in `A0` and `tags` in `A1`.
/// `D0` = 0, or -1 with `Errno()` `EINVAL` for a `NULL` or longer than 15 byte
/// name and `ENXIO` for one that is no interface ([`guest_interfaces`]).
/// Each tag's `ti_Data` is where its answer goes, as the autodoc has it; what
/// the answer is for the host's interface or `lo0` is [`IFQ_BASE`]'s tags, and
/// every other tag, and the answers there is nothing to give (the SANA-II
/// device behind the interface, the packet counters), leave their storage as
/// it was, as the autodoc says unavailable values do.
fn query_interface_tag_list_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let mut tags = ctx.cpu.address_register(AddressRegister(1));
    let fail = |ctx: &mut HandlerContext<'_, C>, errno: i32| {
        ctx.bsdsocket.set_errno(ctx.mem, errno);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    };
    if name_ptr == 0 {
        fail(ctx, EINVAL);
        return Ok(());
    }
    let name = crate::guestmem::read_c_string(ctx.mem, name_ptr);
    if name.len() > 15 {
        fail(ctx, EINVAL);
        return Ok(());
    }
    let Some(interface) = guest_interfaces(ctx.bsdsocket.access)
        .into_iter()
        .find(|i| i.name.as_bytes() == name.as_slice())
    else {
        fail(ctx, ENXIO);
        return Ok(());
    };

    // A bound on the tags walked: a list that loops back on itself (TAG_MORE)
    // is the guest's error, and not to hang the host.
    for _ in 0..4096 {
        if tags == 0 {
            break;
        }
        let tag = ctx.mem.read_u32(tags);
        let data = ctx.mem.read_u32(tags.wrapping_add(4));
        match tag {
            TAG_DONE => break,
            TAG_IGNORE => tags = tags.wrapping_add(8),
            TAG_MORE => tags = data,
            TAG_SKIP => tags = tags.wrapping_add(8).wrapping_add(data.wrapping_mul(8)),
            _ => {
                answer_interface_tag(ctx.mem, &interface, tag, data);
                tags = tags.wrapping_add(8);
            }
        }
    }
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// Stores the answer to the `IFQ_*` tag `tag` for `interface` where `data`
/// (the tag's `ti_Data`) points, if there is an answer and somewhere to put it.
fn answer_interface_tag(
    mem: &mut dyn AddressSpace,
    interface: &crate::netif::NetInterface,
    tag: u32,
    data: u32,
) {
    if data == 0 {
        return;
    }
    let sockaddr = |mem: &mut dyn AddressSpace, ip: Ipv4Addr| {
        write_sockaddr_in(mem, data, SocketAddrV4::new(ip, 0));
    };
    match tag {
        IFQ_HARDWARE_ADDRESS_SIZE if interface.hardware.is_some() => mem.write_u32(data, 48),
        IFQ_HARDWARE_ADDRESS => {
            if let Some(mac) = interface.hardware {
                for (k, &b) in mac.iter().enumerate() {
                    mem.write_u8(data.wrapping_add(k as u32), b);
                }
            }
        }
        IFQ_HARDWARE_TYPE if interface.hardware.is_some() => {
            mem.write_u32(data, S2WIRETYPE_ETHERNET)
        }
        IFQ_MTU | IFQ_HARDWARE_MTU => mem.write_u32(data, interface.mtu),
        IFQ_ADDRESS => sockaddr(mem, interface.address),
        IFQ_NETMASK => sockaddr(mem, interface.netmask),
        IFQ_BROADCAST_ADDRESS => sockaddr(mem, interface.broadcast),
        // No point-to-point partner, and no name server known to the interface.
        IFQ_DESTINATION_ADDRESS | IFQ_PRIMARY_DNS_ADDRESS | IFQ_SECONDARY_DNS_ADDRESS => {
            sockaddr(mem, Ipv4Addr::UNSPECIFIED);
        }
        IFQ_METRIC | IFQ_GET_DEBUG_MODE => mem.write_u32(data, 0),
        // Only interfaces that are up are modelled.
        IFQ_STATE => mem.write_u32(data, SM_UP),
        IFQ_ADDRESS_BIND_TYPE => mem.write_u32(
            data,
            if interface.address_is_static {
                IFABT_STATIC
            } else {
                IFABT_UNKNOWN
            },
        ),
        _ => {}
    }
}

/// The IPv4 networks the guest's interfaces are on: `lo0` alone with
/// [`NetAccess::Loopback`], the host's interfaces otherwise
/// ([`crate::netif`]).
fn guest_ipv4_networks(access: NetAccess) -> Vec<crate::netif::Ipv4Network> {
    match access {
        NetAccess::Loopback => vec![crate::netif::loopback_network()],
        NetAccess::Host => crate::netif::host_ipv4_networks(),
    }
}

/// `In_LocalAddr(address)`, `address` in `D0`. `D0` = 1 if `address` is on a
/// network the guest's interfaces are attached to, as 4.4BSD's
/// `in_localaddr()` has it ([`crate::netif::is_local_address`]), else 0.
fn in_localaddr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let address = Ipv4Addr::from(ctx.cpu.data_register(DataRegister(0)));
    let local = crate::netif::is_local_address(&guest_ipv4_networks(ctx.bsdsocket.access), address);
    ctx.cpu.set_data_register(DataRegister(0), u32::from(local));
    Ok(())
}

/// `In_CanForward(address)`, `address` in `D0`. `D0` = 1 if datagrams for it
/// may be forwarded, 0 if it is on the "this network" or loopback network, or
/// is multicast or reserved ([`crate::netif::can_forward`]).
fn in_canforward_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let address = Ipv4Addr::from(ctx.cpu.data_register(DataRegister(0)));
    ctx.cpu.set_data_register(
        DataRegister(0),
        u32::from(crate::netif::can_forward(address)),
    );
    Ok(())
}

/// Largest `namelen` `gethostname` will honour (more than `HOST_NAME_MAX`
/// on any platform).
#[cfg(unix)]
const HOSTNAME_BUF_CAP: i32 = 1024;

/// `gethostname(name, namelen)`. `D0` = `0` on success, or `-1` with
/// `Errno()` set. A real host `libc::gethostname` call, truncated to
/// fit `namelen` the same way a real kernel truncates it (real BSD
/// `gethostname` silently truncates rather than failing when the
/// buffer is too small -- `bsdsocktest`'s own small-buffer test
/// tolerates either outcome, but truncating is the more real one).
#[cfg(unix)]
fn gethostname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let namelen = ctx.cpu.data_register(DataRegister(0)) as i32;

    if namelen <= 0 {
        ctx.bsdsocket.set_errno(ctx.mem, EINVAL);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    }
    // The guest's length is a raw register: a real host name is at most
    // a few hundred bytes, so never ask for (or fill) more than a
    // generous cap -- `namelen` of 0x7FFFFFFF used to allocate 2 GiB and
    // write every byte of the guest buffer (issue #361).
    let namelen = namelen.min(HOSTNAME_BUF_CAP);
    let mut buf = vec![0u8; namelen as usize];
    // A stack with only its loopback interface has no name of its own:
    // AmiNetXDuo then answers "localhost".
    let rc = if ctx.bsdsocket.access == NetAccess::Loopback {
        let name = LOOPBACK_HOST_NAMES[0].as_bytes();
        let n = name.len().min(buf.len());
        buf[..n].copy_from_slice(&name[..n]);
        0
    } else {
        unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) }
    };
    if rc != 0 {
        let code = translate_errno(&std::io::Error::last_os_error());
        ctx.bsdsocket.set_errno(ctx.mem, code);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    }
    // Real gethostname NUL-terminates within namelen; a real host libc
    // call already did that, but ensure it here too in case the host's
    // name is exactly namelen bytes with no room left for the NUL (some
    // platforms don't guarantee truncation leaves room for it).
    buf[namelen as usize - 1] = 0;
    // The name and its NUL, not the zero fill after it.
    let used = buf
        .iter()
        .position(|&b| b == 0)
        .map_or(buf.len(), |n| n + 1);
    for (i, &b) in buf[..used].iter().enumerate() {
        ctx.mem.write_u8(name_ptr.wrapping_add(i as u32), b);
    }
    ctx.bsdsocket.set_errno(ctx.mem, 0);
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// `gethostid()`. `D0` = a real, non-zero host-identifying value, via
/// `libc::gethostid` -- the same real machine identifier real
/// `bsdsocket.library` also just forwards from the host TCP/IP stack's
/// own idea of it.
#[cfg(unix)]
fn gethostid_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    // AmiNetXDuo answers the address of its first interface, which a
    // stack with only its loopback interface hasn't configured: 0.
    let id = if ctx.bsdsocket.access == NetAccess::Loopback {
        0
    } else {
        unsafe { libc::gethostid() }
    };
    ctx.cpu.set_data_register(DataRegister(0), id as u32);
    Ok(())
}

/// See the Unix versions' own docs -- this runtime's own Windows
/// support is unverified at runtime, so these honestly report "not
/// found"/"not supported" rather than guessing at Winsock equivalents
/// nobody has run.
#[cfg(not(unix))]
fn getservbyname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}
#[cfg(not(unix))]
fn getservbyport_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}
#[cfg(not(unix))]
fn getprotobyname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}
#[cfg(not(unix))]
fn getprotobynumber_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}
#[cfg(not(unix))]
fn gethostname_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
    ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    Ok(())
}
#[cfg(not(unix))]
fn gethostid_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

// --- getaddrinfo/freeaddrinfo/gai_strerror/getnameinfo, as AmiNetXDuo's
// src/bsdsocket/addrinfo.c has them in a build without IPv6:
// getaddrinfo() answers AF_INET only, with at most one address.

/// `struct addrinfo` (32 bytes): `ai_flags`, `ai_family`, `ai_socktype`,
/// `ai_protocol`, `ai_addrlen`, `ai_addr`, `ai_canonname`, `ai_next`.
const ADDRINFO_SIZE: u32 = 32;
const AI_ADDR_OFFSET: u32 = 20;
const AI_CANONNAME_OFFSET: u32 = 24;
const AI_NEXT_OFFSET: u32 = 28;

/// `sockaddr_in6` with `sin6_len` (28 bytes): `sin6_len`, `sin6_family`,
/// `sin6_port`, `sin6_flowinfo`, `sin6_addr` (at 8), `sin6_scope_id`.
/// The NDK headers' version with `AF_INET6` 23 has the family at byte 0
/// and padding at byte 1, at the same size and offsets otherwise.
const SOCKADDR_IN6_SIZE: u32 = 28;

/// The `ai_flags` `getaddrinfo()` accepts: AmiNetXDuo's `AI_MASK`,
/// `AI_EXT` and `AI_ADDRCONFIG`.
const AI_ACCEPTED: i32 =
    AI_PASSIVE | AI_CANONNAME | AI_NUMERICHOST | AI_NUMERICSERV | AI_EXT | AI_ADDRCONFIG;

/// The flags `getnameinfo()` accepts.
const NI_ACCEPTED: u32 =
    NI_NUMERICHOST | NI_NUMERICSERV | NI_NOFQDN | NI_NAMEREQD | NI_DGRAM | NI_WITHSCOPEID;

/// `gai_strerror()`'s messages, AmiNetXDuo's text for each code.
const GAI_MESSAGES: [(i32, &str); 14] = [
    (0, "no error"),
    (EAI_BADFLAGS, "invalid value for ai_flags"),
    (EAI_NONAME, "name or service is not known"),
    (EAI_AGAIN, "temporary failure in name resolution"),
    (EAI_FAIL, "non-recoverable failure in name resolution"),
    (EAI_NODATA, "no address associated with name"),
    (EAI_FAMILY, "ai_family not supported"),
    (EAI_SOCKTYPE, "ai_socktype not supported"),
    (EAI_SERVICE, "service not supported for ai_socktype"),
    (EAI_ADDRFAMILY, "address family for name not supported"),
    (EAI_MEMORY, "memory allocation failure"),
    (EAI_SYSTEM, "system error"),
    (EAI_BADHINTS, "invalid value for hints"),
    (EAI_PROTOCOL, "resolved protocol is unknown"),
];

/// `gai_strerror()`'s answer to a code not in [`GAI_MESSAGES`].
const GAI_UNKNOWN_MESSAGE: &str = "unknown error";

/// Every `gai_strerror()` text, in the order [`gai_strerror_handler`]
/// lays them out in guest memory: [`GAI_MESSAGES`], then
/// [`GAI_UNKNOWN_MESSAGE`].
fn gai_strerror_texts() -> impl Iterator<Item = &'static str> + Clone {
    GAI_MESSAGES
        .iter()
        .map(|&(_, text)| text)
        .chain(std::iter::once(GAI_UNKNOWN_MESSAGE))
}

/// The position of `gai_strerror(errnum)`'s text in
/// [`gai_strerror_texts`].
fn gai_strerror_index(errnum: i32) -> usize {
    GAI_MESSAGES
        .iter()
        .position(|&(code, _)| code == errnum)
        .unwrap_or(GAI_MESSAGES.len())
}

/// A `getaddrinfo()` port: strict decimal up to 65535, as AmiNetXDuo's
/// `bsd_gai_number()` reads it.
fn parse_gai_port(s: &[u8]) -> Option<u16> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.iter().try_fold(0u16, |value, &c| {
        value.checked_mul(10)?.checked_add(u16::from(c - b'0'))
    })
}

/// `getaddrinfo()`'s hints, validated as AmiNetXDuo does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AddrInfoHints {
    flags: i32,
    family: i32,
    socktype: i32,
    protocol: i32,
}

/// Reads and checks the `struct addrinfo` hints at `ptr` (`NULL` for
/// none): `EAI_BADHINTS` if any field but the first four is set,
/// `EAI_BADFLAGS`, `EAI_FAMILY` (anything but `AF_UNSPEC` and `AF_INET`,
/// as in an IPv4-only build), `EAI_SOCKTYPE` or `EAI_PROTOCOL` for a
/// value it doesn't take, and `EAI_SOCKTYPE` for a protocol of the other
/// socket type.
fn read_addrinfo_hints(mem: &dyn AddressSpace, ptr: u32) -> Result<AddrInfoHints, i32> {
    if ptr == 0 {
        return Ok(AddrInfoHints::default());
    }
    let field = |offset: u32| mem.read_u32(ptr.wrapping_add(offset));
    if (16..ADDRINFO_SIZE)
        .step_by(4)
        .any(|offset| field(offset) != 0)
    {
        return Err(EAI_BADHINTS);
    }
    let hints = AddrInfoHints {
        flags: field(0) as i32,
        family: field(4) as i32,
        socktype: field(8) as i32,
        protocol: field(12) as i32,
    };
    if hints.flags & !AI_ACCEPTED != 0 {
        return Err(EAI_BADFLAGS);
    }
    if hints.family != AF_UNSPEC && hints.family != AF_INET {
        return Err(EAI_FAMILY);
    }
    if !matches!(hints.socktype, 0 | SOCK_STREAM | SOCK_DGRAM) {
        return Err(EAI_SOCKTYPE);
    }
    if !matches!(hints.protocol, 0 | IPPROTO_TCP | IPPROTO_UDP) {
        return Err(EAI_PROTOCOL);
    }
    if (hints.socktype, hints.protocol) == (SOCK_STREAM, IPPROTO_UDP)
        || (hints.socktype, hints.protocol) == (SOCK_DGRAM, IPPROTO_TCP)
    {
        return Err(EAI_SOCKTYPE);
    }
    Ok(hints)
}

/// The port of `getaddrinfo()`'s `servname` (`None` or empty: 0), and
/// the socket type it implies, as AmiNetXDuo's `bsd_gai_service()` finds
/// it: a number as it is; a name from the services database for the
/// hinted type's protocol, or with no type hinted, for TCP and then UDP.
/// `EAI_NONAME` for a name with `AI_NUMERICSERV`, `EAI_SERVICE` for an
/// unknown one.
fn gai_service(servname: Option<&[u8]>, flags: i32, socktype: i32) -> Result<(u16, i32), i32> {
    let Some(servname) = servname.filter(|s| !s.is_empty()) else {
        return Ok((0, socktype));
    };
    if let Some(port) = parse_gai_port(servname) {
        return Ok((port, socktype));
    }
    if flags & AI_NUMERICSERV != 0 {
        return Err(EAI_NONAME);
    }
    let proto = if socktype == SOCK_DGRAM { "udp" } else { "tcp" };
    if let Some(port) = service_port_by_name(servname, proto) {
        return Ok((port, socktype));
    }
    if socktype == 0
        && let Some(port) = service_port_by_name(servname, "udp")
    {
        return Ok((port, SOCK_DGRAM));
    }
    Err(EAI_SERVICE)
}

/// The port the host's services database has for `name` and `proto`.
#[cfg(unix)]
fn service_port_by_name(name: &[u8], proto: &str) -> Option<u16> {
    let name_c = std::ffi::CString::new(name).ok()?;
    let proto_c = std::ffi::CString::new(proto).ok()?;
    let raw = unsafe { libc::getservbyname(name_c.as_ptr(), proto_c.as_ptr()) };
    // s_port is in network byte order: see getservbyname_handler.
    (!raw.is_null()).then(|| u16::from_be(unsafe { (*raw).s_port } as u16))
}

/// The name the host's services database has for `port` and `proto`.
#[cfg(unix)]
fn service_name_by_port(port: u16, proto: &str) -> Option<Vec<u8>> {
    let proto_c = std::ffi::CString::new(proto).ok()?;
    let raw = unsafe { libc::getservbyport(port.to_be() as libc::c_int, proto_c.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    Some(
        unsafe { std::ffi::CStr::from_ptr((*raw).s_name) }
            .to_bytes()
            .to_vec(),
    )
}

/// See the Unix version: no services database here, as for
/// [`getservbyname_handler`].
#[cfg(not(unix))]
fn service_port_by_name(_name: &[u8], _proto: &str) -> Option<u16> {
    None
}

#[cfg(not(unix))]
fn service_name_by_port(_port: u16, _proto: &str) -> Option<Vec<u8>> {
    None
}

/// The host's resolver's `EAI_*` code as the library's: AmiNetXDuo's
/// `bsd_gai_error()` keeps "try again", memory and hard failures apart,
/// and calls everything else `EAI_NONAME`.
#[cfg(unix)]
fn host_gai_error(code: i32) -> i32 {
    match code {
        libc::EAI_AGAIN => EAI_AGAIN,
        libc::EAI_MEMORY => EAI_MEMORY,
        libc::EAI_FAIL => EAI_FAIL,
        _ => EAI_NONAME,
    }
}

/// The first IPv4 address the host's resolver has for `name`, or the
/// `EAI_*` code of its failure. A real, blocking lookup, as
/// [`gethostbyname_handler`]'s.
#[cfg(unix)]
fn host_addr_by_name(name: &[u8]) -> Result<Ipv4Addr, i32> {
    let name_c = std::ffi::CString::new(name).map_err(|_| EAI_NONAME)?;
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_INET;
    let mut res: *mut libc::addrinfo = std::ptr::null_mut();
    let rc = unsafe { libc::getaddrinfo(name_c.as_ptr(), std::ptr::null(), &hints, &mut res) };
    if rc != 0 {
        return Err(host_gai_error(rc));
    }
    let mut found = None;
    let mut ai = res;
    while !ai.is_null() {
        let entry = unsafe { &*ai };
        if entry.ai_family == libc::AF_INET && !entry.ai_addr.is_null() {
            let sin = unsafe { &*entry.ai_addr.cast::<libc::sockaddr_in>() };
            found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            break;
        }
        ai = entry.ai_next;
    }
    unsafe { libc::freeaddrinfo(res) };
    found.ok_or(EAI_NONAME)
}

/// The name the host's resolver has for `addr`, or the `EAI_*` code of
/// its failure. A real, blocking lookup, as [`gethostbyaddr_handler`]'s.
#[cfg(unix)]
fn host_name_by_addr(addr: Ipv4Addr) -> Result<Vec<u8>, i32> {
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_addr.s_addr = u32::from(addr).to_be();
    let mut host_buf = [0 as libc::c_char; libc::NI_MAXHOST as usize];
    let rc = unsafe {
        libc::getnameinfo(
            (&raw const sa).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            host_buf.as_mut_ptr(),
            host_buf.len() as libc::socklen_t,
            std::ptr::null_mut(),
            0,
            libc::NI_NAMEREQD,
        )
    };
    if rc != 0 {
        return Err(host_gai_error(rc));
    }
    Ok(unsafe { std::ffi::CStr::from_ptr(host_buf.as_ptr()) }
        .to_bytes()
        .to_vec())
}

/// See the Unix version: `std::net`'s resolver, which doesn't tell
/// failures apart.
#[cfg(not(unix))]
fn host_addr_by_name(name: &[u8]) -> Result<Ipv4Addr, i32> {
    let name = std::str::from_utf8(name).map_err(|_| EAI_NONAME)?;
    (name, 0u16)
        .to_socket_addrs()
        .map_err(|_| EAI_NONAME)?
        .find_map(|sa| match sa {
            std::net::SocketAddr::V4(v4) => Some(*v4.ip()),
            std::net::SocketAddr::V6(_) => None,
        })
        .ok_or(EAI_NONAME)
}

/// See the Unix version and [`gethostbyaddr_handler`]'s: no reverse
/// lookup here, so `getnameinfo()` answers numeric hosts.
#[cfg(not(unix))]
fn host_name_by_addr(_addr: Ipv4Addr) -> Result<Vec<u8>, i32> {
    Err(EAI_NONAME)
}

impl BsdSocketState {
    /// The IPv4 address `getaddrinfo()` resolves the name `name` to, or
    /// its `EAI_*` code. With [`NetAccess::Loopback`], only the loopback
    /// host table: any other name fails with `EAI_AGAIN`, as AmiNetXDuo's
    /// does with no name server to ask.
    fn addr_by_name(&self, name: &[u8]) -> Result<Ipv4Addr, i32> {
        match self.access {
            NetAccess::Host => host_addr_by_name(name),
            NetAccess::Loopback => loopback_host_by_name(&String::from_utf8_lossy(name))
                .map(|(_, addr)| addr)
                .map_err(|_| EAI_AGAIN),
        }
    }

    /// The name `getnameinfo()` finds for `addr`, or its `EAI_*` code.
    /// With [`NetAccess::Loopback`], only the loopback host table's
    /// `127.0.0.1`: a 169.254/16 address fails with `EAI_NONAME`, as
    /// AmiNetXDuo asks no unicast server about those, and any other with
    /// `EAI_AGAIN`, as there is no name server to ask.
    fn name_by_addr(&self, addr: Ipv4Addr) -> Result<Vec<u8>, i32> {
        match self.access {
            NetAccess::Host => host_name_by_addr(addr),
            NetAccess::Loopback if addr == Ipv4Addr::LOCALHOST => {
                Ok(LOOPBACK_HOST_NAMES[0].as_bytes().to_vec())
            }
            NetAccess::Loopback if addr.is_link_local() => Err(EAI_NONAME),
            NetAccess::Loopback => Err(EAI_AGAIN),
        }
    }

    /// Whether `AI_ADDRCONFIG` finds an IPv4 address configured: an
    /// interface other than loopback has one. The host's network is
    /// taken to have one; a stack with only its loopback interface has
    /// none.
    fn ipv4_configured(&self) -> bool {
        self.access == NetAccess::Host
    }
}

/// Builds one `getaddrinfo()` result node in a single guest allocation:
/// the `struct addrinfo`, then its `sockaddr_in`, then the canonical name
/// if there is one. `None` if the guest heap is full.
fn build_addrinfo_node<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    socktype: i32,
    protocol: i32,
    sa: SocketAddrV4,
    canonname: Option<&[u8]>,
) -> Option<u32> {
    let name_size = canonname.map_or(0, |name| name.len() as u32 + 1);
    let node = ctx
        .heap
        .alloc(&mut *ctx.mem, ADDRINFO_SIZE + SOCKADDR_IN_SIZE + name_size)
        .ok()?;
    let addr = node + ADDRINFO_SIZE;
    let name = addr + SOCKADDR_IN_SIZE;
    ctx.mem.write_u32(node, 0); // ai_flags
    ctx.mem.write_u32(node + 4, AF_INET as u32); // ai_family
    ctx.mem.write_u32(node + 8, socktype as u32); // ai_socktype
    ctx.mem.write_u32(node + 12, protocol as u32); // ai_protocol
    ctx.mem.write_u32(node + 16, SOCKADDR_IN_SIZE); // ai_addrlen
    ctx.mem.write_u32(node + AI_ADDR_OFFSET, addr);
    ctx.mem.write_u32(
        node + AI_CANONNAME_OFFSET,
        if canonname.is_some() { name } else { 0 },
    );
    ctx.mem.write_u32(node + AI_NEXT_OFFSET, 0);
    write_sockaddr_in(ctx.mem, addr, sa);
    if let Some(canonname) = canonname {
        crate::guestmem::write_c_string(ctx.mem, name, canonname);
    }
    ctx.bsdsocket.addrinfo_nodes.insert(node);
    Some(node)
}

/// [`getaddrinfo_handler`]'s lookup: the result list, or an `EAI_*`
/// code. Follows AmiNetXDuo's `bsd_getaddrinfo()` step by step.
fn getaddrinfo_lookup<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    nodename: Option<&[u8]>,
    servname: Option<&[u8]>,
    hints_ptr: u32,
) -> Result<(u32, SocketAddrV4), i32> {
    let nodename = nodename.filter(|s| !s.is_empty());
    if nodename.is_none() && servname.is_none_or(|s| s.is_empty()) {
        return Err(EAI_NONAME);
    }
    let hints = read_addrinfo_hints(ctx.mem, hints_ptr)?;
    let mut socktype = hints.socktype;
    if socktype == 0 && hints.protocol != 0 {
        socktype = if hints.protocol == IPPROTO_UDP {
            SOCK_DGRAM
        } else {
            SOCK_STREAM
        };
    }
    let (port, socktype) = gai_service(servname, hints.flags, socktype)?;
    let socktype = if socktype == 0 { SOCK_STREAM } else { socktype };
    let protocol = match hints.protocol {
        0 if socktype == SOCK_DGRAM => IPPROTO_UDP,
        0 => IPPROTO_TCP,
        protocol => protocol,
    };
    let allow4 = hints.flags & AI_ADDRCONFIG == 0 || ctx.bsdsocket.ipv4_configured();
    let canonname = nodename.filter(|_| hints.flags & AI_CANONNAME != 0);

    let addr = match nodename {
        // The address a server binds to with AI_PASSIVE, or else the one a
        // client on this machine connects to.
        None if !allow4 => return Err(EAI_ADDRFAMILY),
        None if hints.flags & AI_PASSIVE != 0 => Ipv4Addr::UNSPECIFIED,
        None => Ipv4Addr::LOCALHOST,
        Some(name) => match parse_dotted_quad(name) {
            Some(_) if !allow4 => return Err(EAI_ADDRFAMILY),
            Some(addr) => Ipv4Addr::from(addr),
            None if hints.flags & AI_NUMERICHOST != 0 => return Err(EAI_NONAME),
            // AI_ADDRCONFIG with no IPv4 address configured asks nothing.
            None if !allow4 => return Err(EAI_NONAME),
            None => ctx.bsdsocket.addr_by_name(name)?,
        },
    };
    let sa = SocketAddrV4::new(addr, port);
    let node = build_addrinfo_node(ctx, socktype, protocol, sa, canonname).ok_or(EAI_MEMORY)?;
    Ok((node, sa))
}

/// `getaddrinfo(nodename, servname, hints, res)`. `D0` = `0` with `*res`
/// pointing at the result list, or an `EAI_*` code with `*res` `NULL`
/// (`EAI_FAIL` if `res` is `NULL`). Answers `AF_INET` only, with one
/// address, as AmiNetXDuo's build without IPv6 does. The list belongs to
/// the library until [`freeaddrinfo_handler`] frees it.
///
/// A numeric host is a strict dotted quad ([`parse_dotted_quad`]); a
/// name resolves through the host's resolver, or with
/// [`NetAccess::Loopback`] only from the loopback host table, failing
/// with `EAI_AGAIN` otherwise. A service name comes from the host's
/// services database in either mode: that is no network access.
fn getaddrinfo_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let node_ptr = ctx.cpu.address_register(AddressRegister(0));
    let serv_ptr = ctx.cpu.address_register(AddressRegister(1));
    let hints_ptr = ctx.cpu.address_register(AddressRegister(2));
    let res_ptr = ctx.cpu.address_register(AddressRegister(3));

    if res_ptr == 0 {
        ctx.cpu.set_data_register(DataRegister(0), EAI_FAIL as u32);
        return Ok(());
    }
    ctx.mem.write_u32(res_ptr, 0);

    let read =
        |mem: &C::Memory, ptr: u32| (ptr != 0).then(|| crate::guestmem::read_c_string(mem, ptr));
    let nodename = read(ctx.mem, node_ptr);
    let servname = read(ctx.mem, serv_ptr);
    let result = getaddrinfo_lookup(ctx, nodename.as_deref(), servname.as_deref(), hints_ptr);

    let shown = |s: &Option<Vec<u8>>| {
        s.as_ref().map_or("NULL".to_string(), |s| {
            format!("{:?}", String::from_utf8_lossy(s))
        })
    };
    let call = format!("getaddrinfo({}, {})", shown(&nodename), shown(&servname));
    let code = match result {
        Ok((node, sa)) => {
            ctx.mem.write_u32(res_ptr, node);
            *ctx.call_detail = Some(format!("{call} -> {sa}"));
            0
        }
        Err(code) => {
            *ctx.call_detail = Some(format!("{call} -> failed ({code})"));
            code
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), code as u32);
    Ok(())
}

/// `freeaddrinfo(ai)`. Frees `ai` and the nodes after it, as
/// AmiNetXDuo's does, so a tail of a list may be freed on its own. Stops
/// at the first node [`getaddrinfo_handler`] didn't hand out or that is
/// already free: a stray pointer frees nothing.
fn freeaddrinfo_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let mut ai = ctx.cpu.address_register(AddressRegister(0));
    while ai != 0 && ctx.bsdsocket.addrinfo_nodes.remove(&ai) {
        let next = ctx.mem.read_u32(ai.wrapping_add(AI_NEXT_OFFSET));
        let _ = ctx.heap.free(ai);
        ai = next;
    }
    Ok(())
}

/// `gai_strerror(errnum)`, `errnum` in `A0`. `D0` = AmiNetXDuo's message
/// for the code, or `"unknown error"`. The messages stay valid for the
/// library's lifetime: they are allocated once, on the first call.
fn gai_strerror_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let errnum = ctx.cpu.address_register(AddressRegister(0)) as i32;
    let texts = gai_strerror_texts();

    let pool = match ctx.bsdsocket.gai_messages {
        Some(pool) => pool,
        None => {
            let size: u32 = texts.clone().map(|text| text.len() as u32 + 1).sum();
            let pool =
                ctx.heap
                    .alloc(&mut *ctx.mem, size)
                    .map_err(|e| DispatchError::HandlerFailed {
                        library: "bsdsocket.library".to_string(),
                        lvo: -816,
                        handler_name: "gai_strerror".to_string(),
                        message: format!("gai_strerror: guest heap allocation failed: {e}"),
                    })?;
            let mut at = pool;
            for text in texts.clone() {
                crate::guestmem::write_c_string(ctx.mem, at, text.as_bytes());
                at += text.len() as u32 + 1;
            }
            ctx.bsdsocket.gai_messages = Some(pool);
            pool
        }
    };
    let offset: u32 = texts
        .take(gai_strerror_index(errnum))
        .map(|text| text.len() as u32 + 1)
        .sum();
    ctx.cpu.set_data_register(DataRegister(0), pool + offset);
    Ok(())
}

/// The family of the socket address at `sa`, `salen` bytes long, as
/// AmiNetXDuo's `bsd_sa_family()` tells it (with IPv6): `sin6_family` 28
/// at byte 1, or the NDK headers' 23 at byte 0 or 1, needs the 28 bytes
/// of a `sockaddr_in6`; a 23 alongside an `AF_INET` byte 1 counts only
/// at exactly that length, since a `sockaddr_in` is 16 bytes. Both
/// spellings of `AF_INET6` come back as [`AF_INET6`]. `None` for an
/// unknown family or a length too short for it.
fn sockaddr_family(mem: &dyn AddressSpace, sa: u32, salen: u32) -> Option<i32> {
    if salen < SOCKADDR_IN_SIZE {
        return None;
    }
    let b0 = i32::from(mem.read_u8(sa));
    let b1 = i32::from(mem.read_u8(sa.wrapping_add(1)));
    if b1 == AF_INET6
        || ((b0 == AF_INET6_23 || b1 == AF_INET6_23)
            && (b1 != AF_INET || salen == SOCKADDR_IN6_SIZE))
    {
        return (salen >= SOCKADDR_IN6_SIZE).then_some(AF_INET6);
    }
    if b1 == AF_INET {
        return Some(AF_INET);
    }
    (b1 == AF_UNSPEC && b0 <= SOCKADDR_IN_SIZE as i32).then_some(AF_UNSPEC)
}

/// What [`getnameinfo_lookup`] wrote: the host and the service text.
type NameInfo = (Option<Vec<u8>>, Option<Vec<u8>>);

/// [`getnameinfo_handler`]'s work, following AmiNetXDuo's
/// `bsd_getnameinfo()` with IPv6: `Ok` with what it wrote, or an `EAI_*`
/// code.
fn getnameinfo_lookup<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<NameInfo, i32> {
    let sa = ctx.cpu.address_register(AddressRegister(0));
    let salen = ctx.cpu.data_register(DataRegister(0));
    let host = ctx.cpu.address_register(AddressRegister(1));
    let hostlen = ctx.cpu.data_register(DataRegister(1));
    let serv = ctx.cpu.address_register(AddressRegister(2));
    let servlen = ctx.cpu.data_register(DataRegister(2));
    let flags = ctx.cpu.data_register(DataRegister(3));

    if sa == 0 {
        return Err(EAI_FAIL);
    }
    let want_host = host != 0 && hostlen != 0;
    let want_serv = serv != 0 && servlen != 0;
    if !want_host && !want_serv {
        return Err(EAI_NONAME);
    }
    if flags & !NI_ACCEPTED != 0 {
        return Err(EAI_BADFLAGS);
    }
    let family = sockaddr_family(ctx.mem, sa, salen);
    if family != Some(AF_INET) && family != Some(AF_INET6) {
        return Err(EAI_FAMILY);
    }
    let port = ctx.mem.read_u16(sa.wrapping_add(2));
    // The IPv4 address whose name is looked up: an AF_INET address, or
    // the one an IPv4-mapped address embeds (RFC 3493 6.2). Then whether
    // the address is "::", and its numeric text.
    let (v4, unspecified, numeric) = if family == Some(AF_INET) {
        let v4 = Ipv4Addr::from(ctx.mem.read_u32(sa.wrapping_add(4)));
        (Some(v4), false, v4.to_string())
    } else {
        let addr: [u8; 16] =
            std::array::from_fn(|k| ctx.mem.read_u8(sa.wrapping_add(8 + k as u32)));
        let v4 = std::net::Ipv6Addr::from(addr).to_ipv4_mapped();
        (v4, addr == [0; 16], format_inet6(&addr))
    };

    let mut host_text = None;
    if want_host {
        // RFC 3493 6.2: "::" is no host to look up.
        if unspecified {
            return Err(EAI_NONAME);
        }
        // Only IPv4 addresses are looked up: AmiNetXDuo has no reverse
        // lookup of IPv6 addresses.
        let found = match v4 {
            Some(v4) if flags & NI_NUMERICHOST == 0 => ctx.bsdsocket.name_by_addr(v4),
            _ => Err(EAI_NONAME),
        };
        let name = match found {
            Ok(mut name) => {
                if flags & NI_NOFQDN != 0
                    && let Some(dot) = name.iter().position(|&c| c == b'.')
                {
                    name.truncate(dot);
                }
                name
            }
            Err(code) if flags & NI_NAMEREQD != 0 => return Err(code),
            Err(_) => numeric.into_bytes(),
        };
        // POSIX says EAI_OVERFLOW, which the NDK lacks: AmiNetXDuo answers
        // EAI_MEMORY.
        if name.len() as u64 >= u64::from(hostlen) {
            return Err(EAI_MEMORY);
        }
        crate::guestmem::write_c_string(ctx.mem, host, &name);
        host_text = Some(name);
    }

    let mut serv_text = None;
    if want_serv {
        let proto = if flags & NI_DGRAM != 0 { "udp" } else { "tcp" };
        let name = if flags & NI_NUMERICSERV == 0 {
            service_name_by_port(port, proto)
        } else {
            None
        };
        let name = name.unwrap_or_else(|| port.to_string().into_bytes());
        if name.len() as u64 >= u64::from(servlen) {
            return Err(EAI_MEMORY);
        }
        crate::guestmem::write_c_string(ctx.mem, serv, &name);
        serv_text = Some(name);
    }
    Ok((host_text, serv_text))
}

/// `getnameinfo(sa, salen, host, hostlen, serv, servlen, flags)`. `D0` =
/// `0` with the host and service text written to the buffers given, or
/// an `EAI_*` code. Looks up the name of an `AF_INET` address (or of the
/// IPv4 address in an IPv4-mapped one) as [`getaddrinfo_handler`] looks
/// up addresses; other IPv6 addresses are always numeric, as in
/// AmiNetXDuo. Without a name, the host is numeric, or with
/// `NI_NAMEREQD` the lookup's `EAI_*` code is the result. A text that
/// doesn't fit its buffer fails with `EAI_MEMORY`.
fn getnameinfo_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let code = match getnameinfo_lookup(ctx) {
        Ok((host, serv)) => {
            let shown = |s: Option<Vec<u8>>| {
                s.map_or("-".to_string(), |s| {
                    format!("{:?}", String::from_utf8_lossy(&s))
                })
            };
            *ctx.call_detail = Some(format!("getnameinfo -> {} {}", shown(host), shown(serv)));
            0
        }
        Err(code) => {
            *ctx.call_detail = Some(format!("getnameinfo -> failed ({code})"));
            code
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), code as u32);
    Ok(())
}

/// What [`SBTC_HAVE_TAGS`] says of the `SBTC_HAVE_*` tag `code`, `None` if it
/// is not one of them.
fn have_tag(code: u32) -> Option<bool> {
    SBTC_HAVE_TAGS
        .iter()
        .find(|&&(tag, _)| tag == code)
        .map(|&(_, have)| have)
}

/// Stores the answer to a `SocketBaseTagList()` `GET` tag: through the
/// pointer in `ti_Data` if the tag is `by_ref` (`SBTM_GETREF()`), and, as
/// the autodoc's "by value" has it (`SBTM_GETVAL()`), into the tag item's own
/// `ti_Data` otherwise. `item` is the address of the tag item. A `NULL`
/// reference is nowhere to store, and ignored.
fn store_tag_value(mem: &mut dyn AddressSpace, item: u32, by_ref: bool, value: u32) {
    let data = item.wrapping_add(4);
    if by_ref {
        let target = mem.read_u32(data);
        if target != 0 {
            mem.write_u32(target, value);
        }
    } else {
        mem.write_u32(data, value);
    }
}

/// `SocketBaseTagList(tags)`. `D0` = `0` on success, or (real
/// `SocketBaseTagList`'s own documented `RESULT` contract, a real
/// Roadshow Autodoc, not invented) the positive 1-based index of the
/// first tag that genuinely failed -- always `0` here today, since
/// nothing this handler recognizes has a failing case yet (see below).
/// `tags` is a standard AmigaOS `TagItem` array: `{ti_Tag, ti_Data}`
/// pairs, `TAG_DONE`-terminated, with `TAG_IGNORE`/`TAG_MORE`/
/// `TAG_SKIP` control tags honored.
///
/// Tag codes implemented, matching what a real conformance suite
/// (`bsdsocktest`'s `testutil.c` and its `signals`/`misc` categories)
/// actually calls:
///
/// - `SBTC_ERRNOLONGPTR`/`SBTC_HERRNOLONGPTR` (`SET` and `GET`, by value
///   or by reference -- see [`BsdSocketState::errno_ptr`]/[`herrno_ptr`]):
///   the modern, tag-based equivalent of `SetErrnoPtr`, but for `errno`
///   and the *separate* `h_errno` channel respectively. `GET` lazily
///   allocates a real, live-updating storage location on first use (see
///   the match arms below) -- deliberately *not* replicating real
///   Roadshow's own documented bug here (`bsdsocktest`'s bundled
///   `docs/COMPATIBILITY.md`: "Roadshow supports SET but not readback of
///   the registered errno pointer"): that's an incidental defect in one
///   vendor's implementation, not part of `SocketBaseTagList`'s own
///   documented contract, so there's no reason to deliberately reproduce
///   it here the way this codebase reproduces genuine AmigaOS API
///   behavior elsewhere.
/// - `SBTC_BREAKMASK`/`SBTC_SIGEVENTMASK` (`SET`/`GET`): plain
///   round-trip storage, shared with [`set_socket_signals_handler`]'s
///   older `int_mask`/`io_mask` parameters.
/// - `SBTC_DTABLESIZE` (`SET`/`GET`): see [`BsdSocketState::dtablesize`].
/// - `SBTC_RELEASESTRPTR` (`GET`): the address of this library's own
///   version-identifier string.
/// - The `SBTC_HAVE_*` tags (`GET`): whether an API is there, `1` or `0`
///   ([`SBTC_HAVE_TAGS`] says which are).
///
/// A `GET` is by reference (`SBTM_GETREF()`: `ti_Data` points at the place
/// to store the answer) or by value (`SBTM_GETVAL()`: the answer replaces
/// `ti_Data`, in the caller's tag list), as the autodoc has it
/// ([`store_tag_value`]).
///
/// Every other tag code is silently accepted as a no-op (not a failure)
/// -- the whole point of AmigaOS tag lists is forward/backward
/// tolerance: a caller passing a tag this backend doesn't recognize
/// (an extension a newer/different real stack supports) shouldn't fail
/// the entire call over it, only over a tag that's recognized but
/// genuinely invalid (this backend has none of those yet).
///
/// [`herrno_ptr`]: BsdSocketState::herrno_ptr
fn socket_base_tag_list_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let mut tags_ptr = ctx.cpu.address_register(AddressRegister(0));

    loop {
        let ti_tag = ctx.mem.read_u32(tags_ptr);
        let ti_data = ctx.mem.read_u32(tags_ptr.wrapping_add(4));

        match ti_tag {
            TAG_DONE => break,
            TAG_IGNORE => {
                tags_ptr = tags_ptr.wrapping_add(8);
                continue;
            }
            TAG_MORE => {
                tags_ptr = ti_data;
                continue;
            }
            TAG_SKIP => {
                tags_ptr = tags_ptr.wrapping_add(8).wrapping_add(ti_data * 8);
                continue;
            }
            _ => {}
        }

        if ti_tag & TAG_USER != 0 {
            let code = (ti_tag >> 1) & 0x3FFF;
            let have = have_tag(code);
            let by_ref = ti_tag & SBTF_REF != 0;
            let is_set = ti_tag & SBTF_SET != 0;

            match (code, is_set) {
                (SBTC_ERRNOLONGPTR, true) => {
                    let ptr = if by_ref {
                        ctx.mem.read_u32(ti_data)
                    } else {
                        ti_data
                    };
                    ctx.bsdsocket.errno_ptr = if ptr == 0 { None } else { Some(ptr) };
                    ctx.bsdsocket.errno_ptr_size = 4; // the "LONG" in ERRNOLONGPTR
                }
                (SBTC_ERRNOLONGPTR, false) => {
                    // Real bsdsocket.library always has a valid internal
                    // errno storage location, even before a caller ever
                    // calls SetErrnoPtr/sets this tag explicitly -- a
                    // caller is entitled to fetch it and read/write it
                    // directly from then on. Lazily allocate one on first
                    // GET and adopt it as errno_ptr, so it starts
                    // reflecting live updates from the very next
                    // set_errno call.
                    let ptr = match ctx.bsdsocket.errno_ptr {
                        Some(ptr) => ptr,
                        None => {
                            let addr = ctx.heap.alloc(&mut *ctx.mem, 4).map_err(|e| {
                                DispatchError::HandlerFailed {
                                    library: "bsdsocket.library".to_string(),
                                    lvo: -294,
                                    handler_name: "SocketBaseTagList".to_string(),
                                    message: format!(
                                        "SocketBaseTagList: guest heap allocation failed: {e}"
                                    ),
                                }
                            })?;
                            ctx.mem.write_u32(addr, ctx.bsdsocket.last_errno as u32);
                            ctx.bsdsocket.errno_ptr = Some(addr);
                            addr
                        }
                    };
                    store_tag_value(ctx.mem, tags_ptr, by_ref, ptr);
                }
                (SBTC_HERRNOLONGPTR, true) => {
                    let ptr = if by_ref {
                        ctx.mem.read_u32(ti_data)
                    } else {
                        ti_data
                    };
                    ctx.bsdsocket.herrno_ptr = if ptr == 0 { None } else { Some(ptr) };
                }
                (SBTC_HERRNOLONGPTR, false) => {
                    // Same lazy-adoption pattern as SBTC_ERRNOLONGPTR's
                    // GET above, for the separate h_errno channel.
                    let ptr = match ctx.bsdsocket.herrno_ptr {
                        Some(ptr) => ptr,
                        None => {
                            let addr = ctx.heap.alloc(&mut *ctx.mem, 4).map_err(|e| {
                                DispatchError::HandlerFailed {
                                    library: "bsdsocket.library".to_string(),
                                    lvo: -294,
                                    handler_name: "SocketBaseTagList".to_string(),
                                    message: format!(
                                        "SocketBaseTagList: guest heap allocation failed: {e}"
                                    ),
                                }
                            })?;
                            ctx.mem.write_u32(addr, ctx.bsdsocket.last_herrno as u32);
                            ctx.bsdsocket.herrno_ptr = Some(addr);
                            addr
                        }
                    };
                    store_tag_value(ctx.mem, tags_ptr, by_ref, ptr);
                }
                (SBTC_BREAKMASK, true) => {
                    ctx.bsdsocket.breakmask = if by_ref {
                        ctx.mem.read_u32(ti_data)
                    } else {
                        ti_data
                    };
                }
                (SBTC_BREAKMASK, false) => {
                    store_tag_value(ctx.mem, tags_ptr, by_ref, ctx.bsdsocket.breakmask);
                }
                (SBTC_SIGEVENTMASK, true) => {
                    ctx.bsdsocket.sigeventmask = if by_ref {
                        ctx.mem.read_u32(ti_data)
                    } else {
                        ti_data
                    };
                }
                (SBTC_SIGEVENTMASK, false) => {
                    store_tag_value(ctx.mem, tags_ptr, by_ref, ctx.bsdsocket.sigeventmask);
                }
                (SBTC_DTABLESIZE, true) => {
                    let requested = if by_ref {
                        ctx.mem.read_u32(ti_data)
                    } else {
                        ti_data
                    };
                    // A real caller can only ever grow this (see
                    // bsdsocktest's own "may not reduce" comment); clamp
                    // against unbounded guest-driven HashMap growth the
                    // same way MAX_OPEN_SOCKETS already bounds it, one
                    // sane ceiling for a backend with no real OS-level fd
                    // table to actually expand.
                    ctx.bsdsocket.dtablesize = requested
                        .max(MAX_OPEN_SOCKETS as u32)
                        .min(4096)
                        .max(ctx.bsdsocket.dtablesize);
                }
                (SBTC_DTABLESIZE, false) => {
                    store_tag_value(ctx.mem, tags_ptr, by_ref, ctx.bsdsocket.dtablesize);
                }
                (SBTC_RELEASESTRPTR, false) => {
                    let buf = match ctx.bsdsocket.release_str_buf {
                        Some(addr) => addr,
                        None => {
                            let addr = ctx.heap.alloc(&mut *ctx.mem, 32).map_err(|e| {
                                DispatchError::HandlerFailed {
                                    library: "bsdsocket.library".to_string(),
                                    lvo: -294,
                                    handler_name: "SocketBaseTagList".to_string(),
                                    message: format!(
                                        "SocketBaseTagList: guest heap allocation failed: {e}"
                                    ),
                                }
                            })?;
                            crate::guestmem::write_c_string(
                                ctx.mem,
                                addr,
                                b"volamos bsdsocket.library (host passthrough)",
                            );
                            ctx.bsdsocket.release_str_buf = Some(addr);
                            addr
                        }
                    };
                    store_tag_value(ctx.mem, tags_ptr, by_ref, buf);
                }
                (_, false) if have.is_some() => {
                    store_tag_value(ctx.mem, tags_ptr, by_ref, u32::from(have == Some(true)));
                }
                // Every other recognized-vs-unrecognized combination
                // (a GET on a SET-only tag, or a tag code this backend
                // doesn't implement at all) is a documented or
                // deliberate no-op -- see this function's own doc.
                _ => {}
            }
        }

        tags_ptr = tags_ptr.wrapping_add(8);
    }

    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// Registers this module's `bsdsocket.library` handlers, looked up by
/// name through [`BSDSOCKET_LVOS`]. **Not** called from
/// [`crate::dispatch::Runtime::new`] -- see the module docs' "Opt-in,
/// not always-on" section; call sites go through [`crate::dispatch::
/// Runtime::enable_bsdsocket`] instead.
/// `Dup2Socket(old_socket, new_socket)`. `D0` = the new descriptor
/// number, or `-1` with `Errno()` set (`EBADF`, `old_socket` not open).
/// `new_socket == -1` means "pick any free descriptor" (real `dup()`
/// semantics); a non-negative `new_socket` means "duplicate onto
/// exactly this descriptor number" (real `dup2()` semantics, closing
/// whatever was already open there first). Since this backend's fd
/// numbers are its own namespace (not real host fds -- see the module
/// docs), honoring an arbitrary caller-requested target is always
/// possible, unlike a real `dup2()`'s host-fd-table constraints.
/// Duplicated via [`Socket::try_clone`], a real `dup()` of the
/// underlying host socket -- both descriptors refer to the same
/// underlying connection/buffer afterward, exactly like real
/// `Dup2Socket`.
fn dup2_socket_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let old_fd = ctx.cpu.data_register(DataRegister(0)) as i32;
    let new_fd = ctx.cpu.data_register(DataRegister(1)) as i32;

    let Some(entry) = ctx.bsdsocket.sockets.get(&old_fd) else {
        ctx.bsdsocket.set_errno(ctx.mem, EBADF);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    };
    let src_listener = entry.is_listener;
    let src_connected = entry.connected;

    // A real dup2() to a descriptor at or past the table size is EBADF;
    // and numbers are reused like BSD's lowest-free-fd, never counted up
    // forever (a long-running server's later sockets used to land beyond
    // the 256-bit fd_sets WaitSelect can report, and a huge target wrapped
    // the counter onto a live fd -- issue #363).
    if new_fd >= 0 && new_fd as u32 >= ctx.bsdsocket.fd_limit() {
        ctx.bsdsocket.set_errno(ctx.mem, EBADF);
        ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        return Ok(());
    }
    let id = if new_fd < 0 {
        match ctx.bsdsocket.lowest_free_fd() {
            Some(id) => id,
            None => {
                ctx.bsdsocket.set_errno(ctx.mem, EMFILE);
                ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
                return Ok(());
            }
        }
    } else {
        new_fd
    };
    // Only a genuinely new table entry needs the cap -- real dup2(2)
    // reusing an already-open newfd implicitly closes and replaces it
    // (the HashMap::insert below does that for free via SocketEntry's
    // Drop), which doesn't grow the table. socket_handler/accept_handler
    // enforce this same cap on every path that does grow it; this one
    // didn't, letting a guest looping on Dup2Socket(old, -1) grow the
    // real, open-host-fd table without bound.
    let dup = match entry.socket.try_clone() {
        Ok(s) => s,
        Err(e) => {
            let code = translate_errno(&e);
            ctx.bsdsocket.set_errno(ctx.mem, code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
            return Ok(());
        }
    };

    // A dup shares the underlying connection's state -- carry the
    // lifecycle flags over so event classification treats it like the
    // original (see SocketEntry::connected's doc).
    let mut dup_entry = SocketEntry::new(dup);
    dup_entry.is_listener = src_listener;
    dup_entry.connected = src_connected;
    ctx.bsdsocket.sockets.insert(id, dup_entry);
    ctx.bsdsocket.set_errno(ctx.mem, 0);
    ctx.cpu.set_data_register(DataRegister(0), id as u32);
    Ok(())
}

/// `ObtainSocket`/`ReleaseSocket`/`ReleaseCopyOfSocket`: real
/// AmigaOS hands a socket between *processes* by a small integer ID
/// (the classic use: a listening daemon passes an accepted connection
/// to a freshly-launched child process, which calls `ObtainSocket` with
/// the ID its parent got back from `ReleaseSocket`/
/// `ReleaseCopyOfSocket`). This runtime models exactly one guest task
/// with no second process to ever hand a socket to, so there is no
/// honest way to implement the handoff itself -- but real callers
/// (confirmed by `bsdsocktest`'s own `transfer` category) probe for
/// support by calling `ReleaseSocket` and gracefully skipping if it
/// fails, so registering these as a clean, immediate `EOPNOTSUPP`
/// (rather than leaving the LVO unregistered, which crashes the whole
/// run on the "unhandled library call" trap) is the correct behavior:
/// a real caller sees "not supported here" and moves on.
fn release_socket_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.bsdsocket.set_errno(ctx.mem, EOPNOTSUPP);
    ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    Ok(())
}

/// `vsyslog(pri, msg, args)`. No return value. Formats `msg` against
/// the `args` array using the same real `RawDoFmt`-style C-`printf`
/// directive syntax (`%s`/`%d`/`%ld`/`%u`/`%x`/`%c`/`%%`, one 4-byte
/// array slot consumed per directive) that [`crate::execfmt::
/// render_format`] already implements for `dos.library`'s `VPrintf`/
/// `VFPrintf` -- the same "manually-built argument array standing in
/// for varargs" convention `bsdsocktest`'s own `vsyslog` test uses
/// (`ULONG args[1]; args[0] = (ULONG)"test"; vsyslog(pri, "%s", args)`).
/// There is no real host syslog daemon this runtime could forward to,
/// so the rendered message is surfaced the same honest way this
/// module's other "meaningful event" logging already is -- via
/// `call_detail` (visible under `--snoop`/`--verbose`) -- rather than
/// silently discarded.
fn vsyslog_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let pri = ctx.cpu.data_register(DataRegister(0)) as i32;
    let msg_ptr = ctx.cpu.address_register(AddressRegister(0));
    let args_ptr = ctx.cpu.address_register(AddressRegister(1));

    let fmt = crate::guestmem::read_c_string(ctx.mem, msg_ptr);
    let (rendered, _) = crate::execfmt::render_format(ctx.mem, &fmt, args_ptr);
    let text = String::from_utf8_lossy(&rendered);
    *ctx.call_detail = Some(format!("vsyslog(pri={pri}): {text}"));
    Ok(())
}

/// `GetSocketEvents(ULONG *event_ptr)`. `D0` = the fd of one socket with
/// a real, armed `SO_EVENTMASK` event pending (see [`wait_select_poll`]'s
/// event-synthesis pass, which is what actually detects and queues these
/// onto [`SocketEntry::pending_events`]), with `*event_ptr` set to that
/// socket's consumed `FD_*` bits -- or `-1` (leaving `*event_ptr`
/// untouched) if nothing is pending. Retrieval consumes the event (real
/// documented behavior: a second immediate call sees nothing for that
/// fd until it becomes ready again). When more than one socket has a
/// pending event, scans in fd order starting just after
/// [`BsdSocketState::event_cursor`] (wrapping back to the lowest fd) --
/// real `GetSocketEvents` is documented to round-robin across sockets
/// with pending events rather than always favoring the same one,
/// confirmed against `bsdsocktest`'s own round-robin test.
fn get_socket_events_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let event_ptr = ctx.cpu.address_register(AddressRegister(0));

    let mut candidates: Vec<i32> = ctx
        .bsdsocket
        .sockets
        .iter()
        .filter(|(_, e)| e.pending_events != 0)
        .map(|(&fd, _)| fd)
        .collect();
    candidates.sort_unstable();
    let cursor = ctx.bsdsocket.event_cursor;
    let next = candidates
        .iter()
        .find(|&&fd| fd > cursor)
        .or_else(|| candidates.first())
        .copied();

    match next {
        Some(fd) => {
            let entry = ctx
                .bsdsocket
                .sockets
                .get_mut(&fd)
                .expect("fd came from this same sockets map");
            let events = entry.pending_events;
            entry.pending_events = 0;
            ctx.bsdsocket.event_cursor = fd;
            ctx.mem.write_u32(event_ptr, events);
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), fd as u32);
        }
        None => {
            ctx.bsdsocket.set_errno(ctx.mem, 0);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

/// `SetSocketSignals(int_mask, io_mask, urgent_mask)`. No return value.
/// A simpler, older predecessor of `SocketBaseTagList`'s
/// `SBTC_BREAKMASK`/`SBTC_SIGEVENTMASK` tags (same real historical
/// relationship as `SetErrnoPtr` to `SBTC_ERRNOLONGPTR`) -- `int_mask`
/// and `io_mask` map onto exactly those same two pieces of state
/// ([`BsdSocketState::breakmask`]/[`BsdSocketState::sigeventmask`]), so
/// setting either one here is immediately visible through the newer
/// API too, and vice versa. `urgent_mask` (a signal for OOB data across
/// any socket) is accepted but not wired to real delivery -- this
/// backend doesn't detect OOB data at all yet (see the module docs'
/// `FD_OOB` note in the `SO_EVENTMASK`/`GetSocketEvents` section, the
/// same gap `WaitSelect`'s own `exceptfds` has).
fn set_socket_signals_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let int_mask = ctx.cpu.data_register(DataRegister(0));
    let io_mask = ctx.cpu.data_register(DataRegister(1));
    ctx.bsdsocket.breakmask = int_mask;
    ctx.bsdsocket.sigeventmask = io_mask;
    Ok(())
}

pub fn register_bsdsocket_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    base: u32,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    base,
                    BSDSOCKET_LVOS,
                    "bsdsocket.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in BSDSOCKET_LVOS: {e}", $name));
        };
    }
    reg!("socket", socket_handler::<C>);
    reg!("bind", bind_handler::<C>);
    reg!("listen", listen_handler::<C>);
    reg!("accept", accept_handler::<C>);
    reg!("connect", connect_handler::<C>);
    reg!("send", send_handler::<C>);
    reg!("recv", recv_handler::<C>);
    reg!("sendto", sendto_handler::<C>);
    reg!("recvfrom", recvfrom_handler::<C>);
    reg!("shutdown", shutdown_handler::<C>);
    reg!("setsockopt", setsockopt_handler::<C>);
    reg!("getsockopt", getsockopt_handler::<C>);
    reg!("IoctlSocket", ioctl_socket_handler::<C>);
    reg!("getsockname", getsockname_handler::<C>);
    reg!("getpeername", getpeername_handler::<C>);
    reg!("CloseSocket", close_socket_handler::<C>);
    reg!("getdtablesize", getdtablesize_handler::<C>);
    reg!("WaitSelect", wait_select_handler::<C>);
    reg!("Errno", errno_handler::<C>);
    reg!("SetErrnoPtr", set_errno_ptr_handler::<C>);
    reg!("Inet_NtoA", inet_ntoa_handler::<C>);
    reg!("inet_addr", inet_addr_handler::<C>);
    reg!("Inet_LnaOf", inet_lnaof_handler::<C>);
    reg!("Inet_NetOf", inet_netof_handler::<C>);
    reg!("Inet_MakeAddr", inet_makeaddr_handler::<C>);
    reg!("inet_network", inet_network_handler::<C>);
    reg!("gethostbyname", gethostbyname_handler::<C>);
    reg!("gethostbyaddr", gethostbyaddr_handler::<C>);
    reg!("getnetbyname", getnetbyname_handler::<C>);
    reg!("getnetbyaddr", getnetbyaddr_handler::<C>);
    reg!("getservbyname", getservbyname_handler::<C>);
    reg!("getservbyport", getservbyport_handler::<C>);
    reg!("getprotobyname", getprotobyname_handler::<C>);
    reg!("getprotobynumber", getprotobynumber_handler::<C>);
    reg!("gethostname", gethostname_handler::<C>);
    reg!("gethostid", gethostid_handler::<C>);
    reg!("SocketBaseTagList", socket_base_tag_list_handler::<C>);
    reg!("Dup2Socket", dup2_socket_handler::<C>);
    reg!("sendmsg", sendmsg_handler::<C>);
    reg!("recvmsg", recvmsg_handler::<C>);
    reg!("vsyslog", vsyslog_handler::<C>);
    reg!("ObtainSocket", release_socket_handler::<C>);
    reg!("ReleaseSocket", release_socket_handler::<C>);
    reg!("ReleaseCopyOfSocket", release_socket_handler::<C>);
    reg!("GetSocketEvents", get_socket_events_handler::<C>);
    reg!("SetSocketSignals", set_socket_signals_handler::<C>);
    reg!("inet_aton", inet_aton_handler::<C>);
    reg!("inet_ntop", inet_ntop_handler::<C>);
    reg!("inet_pton", inet_pton_handler::<C>);
    reg!("freeaddrinfo", freeaddrinfo_handler::<C>);
    reg!("getaddrinfo", getaddrinfo_handler::<C>);
    reg!("gai_strerror", gai_strerror_handler::<C>);
    reg!("getnameinfo", getnameinfo_handler::<C>);
    reg!("ObtainInterfaceList", obtain_interface_list_handler::<C>);
    reg!("ReleaseInterfaceList", release_interface_list_handler::<C>);
    reg!(
        "QueryInterfaceTagList",
        query_interface_tag_list_handler::<C>
    );
    reg!("In_LocalAddr", in_localaddr_handler::<C>);
    reg!("In_CanForward", in_canforward_handler::<C>);
    reg!("getservent", getservent_handler::<C>);
    reg!("setservent", setservent_handler::<C>);
    reg!("endservent", endservent_handler::<C>);
    reg!("getprotoent", getprotoent_handler::<C>);
    reg!("setprotoent", setprotoent_handler::<C>);
    reg!("endprotoent", endprotoent_handler::<C>);
    reg!("getnetent", getnetent_handler::<C>);
    reg!("setnetent", setnetent_handler::<C>);
    reg!("endnetent", setnetent_handler::<C>);
    reg!("gethostbyname_r", gethostbyname_r_handler::<C>);
    reg!("gethostbyaddr_r", gethostbyaddr_r_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{BSDSOCKET_LIBRARY_BASE, Runtime, StartConfig};
    use crate::memory::FlatMemory;

    #[test]
    fn clamp_guest_len_caps_at_the_address_space_size() {
        // Code review finding: Send/Recv/SendTo/RecvFrom/SendMsg/
        // RecvMsg all took a raw, unchecked guest length and allocated
        // a Vec sized directly from it -- a length near u32::MAX would
        // try to allocate up to 4 GiB in one call, aborting the host
        // process on allocation failure. No real guest buffer can be
        // larger than all of guest memory, so that's the natural cap.
        let mem = FlatMemory::new(0x1_0000);
        assert_eq!(clamp_guest_len(&mem, 100), 100);
        assert_eq!(clamp_guest_len(&mem, 0x1_0000), 0x1_0000);
        assert_eq!(
            clamp_guest_len(&mem, u32::MAX),
            0x1_0000,
            "must clamp to the address space's own size, not try to allocate ~4 GiB"
        );
    }

    fn load_words<M: AddressSpace>(mem: &mut M, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    fn move_imm_to_a(n: u16) -> u16 {
        0x207C | (n << 9)
    }
    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }
    /// `move.l D0,Dn`.
    fn move_d0_to_d(n: u16) -> u16 {
        0x2000 | (n << 9)
    }
    fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
        [0x4EAE, disp as u16]
    }
    const RTS: u16 = 0x4E75;

    fn movea_bsdsocket_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (BSDSOCKET_LIBRARY_BASE >> 16) as u16,
            BSDSOCKET_LIBRARY_BASE as u16,
        ]
    }

    /// `move.l #value,D<n>` as three words (opcode + two 32-bit-immediate
    /// extension words).
    fn push_move_imm_d(words: &mut Vec<u16>, n: u16, value: u32) {
        words.push(move_imm_to_d(n));
        words.push((value >> 16) as u16);
        words.push(value as u16);
    }

    /// `movea.l #value,A<n>` as three words.
    fn push_move_imm_a(words: &mut Vec<u16>, n: u16, value: u32) {
        words.push(move_imm_to_a(n));
        words.push((value >> 16) as u16);
        words.push(value as u16);
    }

    fn runtime_with_program(words: &[u16]) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        rt
    }

    #[test]
    fn lib_negsize_covers_the_last_call() {
        // libnix's libsocket calls getnameinfo() only if lib_NegSize
        // reaches its vector.
        let rt = runtime_with_program(&[RTS]);
        let negsize = rt.memory().read_u16(BSDSOCKET_LIBRARY_BASE + 16);
        assert_eq!(negsize, 822, "getnameinfo is the last vector, -822");
    }

    #[test]
    fn end_to_end_socket_and_close_round_trip() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0); // protocol
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(3)); // D3 = fd (survives the next call)
        words.push(move_d0_to_d(0)); // CloseSocket wants the fd in D0 too
        words.extend_from_slice(&jsr_disp16_a6(-120)); // CloseSocket(fd) -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "CloseSocket on a freshly-opened socket should succeed"
        );
    }

    #[test]
    fn end_to_end_socket_rejects_unsupported_domain() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 99); // an unsupported domain
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = -1
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, EOPNOTSUPP);
    }

    #[test]
    fn end_to_end_inet_addr_and_inet_ntoa_round_trip() {
        let cp_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, cp_addr); // A0 = "127.0.0.1"
        words.extend_from_slice(&jsr_disp16_a6(-180)); // inet_addr -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, cp_addr, b"127.0.0.1");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, 0x7F00_0001, "127.0.0.1 packed big-endian");

        // Round-trip it back through Inet_NtoA in a second run, reusing
        // the same packed value as D0's input.
        let mut words2 = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words2, 0, 0x7F00_0001);
        words2.extend_from_slice(&jsr_disp16_a6(-174)); // Inet_NtoA -> D0 = ptr
        words2.push(RTS);
        let mut rt2 = runtime_with_program(&words2);
        let mut out2 = Vec::new();
        let ptr = rt2.run(&mut out2, None).expect("run should succeed") as u32;
        let text = crate::guestmem::read_c_string(rt2.memory(), ptr);
        assert_eq!(text, b"127.0.0.1");
    }

    #[test]
    fn end_to_end_errno_and_set_errno_ptr_mirror_on_failure() {
        let errno_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, errno_addr); // A0 = &errno mirror
        words.push(move_imm_to_d(0)); // D0 = 4 (LONG size)
        words.push(0);
        words.push(4);
        words.extend_from_slice(&jsr_disp16_a6(-168)); // SetErrnoPtr(a0,d0)
        push_move_imm_d(&mut words, 0, 999); // an fd that was never opened
        words.extend_from_slice(&jsr_disp16_a6(-120)); // CloseSocket(999) -> D0 = -1
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "CloseSocket on an unknown fd should fail");
        assert_eq!(
            rt.memory().read_u32(errno_addr),
            EBADF as u32,
            "SetErrnoPtr's mirror should reflect the failing call's errno"
        );
    }

    #[test]
    fn end_to_end_udp_bind_and_getsockname_reports_real_local_address() {
        let sockaddr_buf: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_DGRAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(3)); // D3 = fd

        // bind(fd, {127.0.0.1:0}, 16) -- the sockaddr_in bytes are
        // written directly into guest memory below (before Runtime::new),
        // since the CPU program only needs the buffer's address.
        const MOVE_D3_TO_D0: u16 = 0x2003; // move.l D3,D0
        words.push(MOVE_D3_TO_D0); // D0 = fd (bind's D0 argument)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind() -> D0

        // getsockname(fd, sockaddr_buf, ...) -- fd is still in D3.
        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_a(&mut words, 1, sockaddr_buf); // namelen ptr, unused
        words.extend_from_slice(&jsr_disp16_a6(-102)); // getsockname() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        // Pre-fill the sockaddr_in buffer bind() will read: 127.0.0.1:0.
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "getsockname should succeed");

        let reported = read_sockaddr_in(rt.memory(), sockaddr_buf);
        assert_eq!(*reported.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(
            reported.port(),
            0,
            "the OS should have assigned a real ephemeral port"
        );
    }

    #[test]
    fn end_to_end_gethostbyname_resolves_localhost_via_the_real_host_resolver() {
        let name_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, name_addr);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // gethostbyname -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, b"localhost");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let hostent = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(hostent, 0, "localhost should always resolve");

        let mem = rt.memory();
        assert_eq!(mem.read_u32(hostent + 8), AF_INET as u32, "h_addrtype");
        assert_eq!(mem.read_u32(hostent + 12), 4, "h_length");
        let addr_list = mem.read_u32(hostent + 16);
        let first_addr_ptr = mem.read_u32(addr_list);
        assert_ne!(first_addr_ptr, 0, "h_addr_list[0] should be non-NULL");
        let ip = Ipv4Addr::from(mem.read_u32(first_addr_ptr));
        assert!(
            ip.is_loopback(),
            "localhost should resolve to a loopback address, got {ip}"
        );
        assert_eq!(
            mem.read_u32(addr_list.wrapping_add(4)),
            0,
            "h_addr_list should be NULL-terminated"
        );

        let name_ptr = mem.read_u32(hostent);
        assert_eq!(crate::guestmem::read_c_string(mem, name_ptr), b"localhost");
    }

    #[test]
    fn end_to_end_gethostbyname_unresolvable_name_fails_with_host_not_found() {
        let name_addr: u32 = 0x1_8000;
        let herrno_addr: u32 = 0x1_8100;
        let tags_addr: u32 = 0x1_8200;

        // SocketBaseTagList(SBTM_SETVAL(SBTC_HERRNOLONGPTR), &herrno, TAG_DONE)
        // -- register a real h_errno mirror first, since a failed
        // gethostbyname reports through *that* channel, not Errno()
        // (see BsdSocketState::set_herrno's doc; confirmed against a
        // real bsdsocktest conformance run, which registers exactly
        // this tag before running a single test).
        const SBTM_SETVAL_HERRNOLONGPTR: u32 = TAG_USER | (SBTC_HERRNOLONGPTR << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_addr);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList() -> D0
        push_move_imm_a(&mut words, 0, name_addr);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // gethostbyname -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        // .invalid is a reserved TLD (RFC 2606) guaranteed to never
        // resolve, avoiding real-network flakiness in this test.
        crate::guestmem::write_c_string(&mut mem, name_addr, b"this-name-does-not-exist.invalid");
        mem.write_u32(tags_addr, SBTM_SETVAL_HERRNOLONGPTR);
        mem.write_u32(tags_addr.wrapping_add(4), herrno_addr);
        mem.write_u32(tags_addr.wrapping_add(8), TAG_DONE);
        mem.write_u32(herrno_addr, 0xDEAD_BEEF); // sentinel: must be overwritten
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "gethostbyname should return NULL on failure");
        assert_eq!(
            rt.memory().read_u32(herrno_addr),
            HOST_NOT_FOUND as u32,
            "h_errno should report HOST_NOT_FOUND through its registered pointer"
        );
    }

    #[test]
    fn end_to_end_gethostbyaddr_resolves_loopback_via_the_real_host_resolver() {
        let addr_buf: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, addr_buf);
        push_move_imm_d(&mut words, 0, 4); // len
        push_move_imm_d(&mut words, 1, AF_INET as u32); // type
        words.extend_from_slice(&jsr_disp16_a6(-216)); // gethostbyaddr -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(addr_buf, u32::from(Ipv4Addr::LOCALHOST));
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let hostent = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(
            hostent, 0,
            "127.0.0.1 should always have some real PTR record on a real host"
        );

        let mem = rt.memory();
        assert_eq!(mem.read_u32(hostent + 8), AF_INET as u32, "h_addrtype");
        assert_eq!(mem.read_u32(hostent + 12), 4, "h_length");
        let addr_list = mem.read_u32(hostent + 16);
        let first_addr_ptr = mem.read_u32(addr_list);
        assert_eq!(
            mem.read_u32(first_addr_ptr),
            u32::from(Ipv4Addr::LOCALHOST),
            "h_addr_list[0] should echo back the original queried address"
        );
        let name_ptr = mem.read_u32(hostent);
        let name = crate::guestmem::read_c_string(mem, name_ptr);
        assert!(
            !name.is_empty(),
            "a real resolved PTR name should be non-empty"
        );
    }

    #[test]
    fn end_to_end_gethostbyaddr_rejects_a_non_af_inet_type_with_host_not_found() {
        let addr_buf: u32 = 0x1_8000;
        let herrno_addr: u32 = 0x1_8100;
        let tags_addr: u32 = 0x1_8200;

        const SBTM_SETVAL_HERRNOLONGPTR: u32 = TAG_USER | (SBTC_HERRNOLONGPTR << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_addr);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // register h_errno mirror

        push_move_imm_a(&mut words, 0, addr_buf);
        push_move_imm_d(&mut words, 0, 4);
        push_move_imm_d(&mut words, 1, 99); // an unsupported address family
        words.extend_from_slice(&jsr_disp16_a6(-216)); // gethostbyaddr -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(addr_buf, u32::from(Ipv4Addr::LOCALHOST));
        mem.write_u32(tags_addr, SBTM_SETVAL_HERRNOLONGPTR);
        mem.write_u32(tags_addr.wrapping_add(4), herrno_addr);
        mem.write_u32(tags_addr.wrapping_add(8), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "gethostbyaddr should return NULL on failure");
        assert_eq!(
            rt.memory().read_u32(herrno_addr),
            HOST_NOT_FOUND as u32,
            "h_errno should report HOST_NOT_FOUND for an unsupported address family"
        );
    }

    #[test]
    fn snoop_detail_reports_a_real_outbound_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = listener.local_addr().unwrap().port();
        // Accept in the background so the connect completes rather than
        // just sitting in the OS's SYN queue -- either way connect()
        // itself would report the same detail, but a real accepted peer
        // makes this test's outcome unambiguous.
        let accept_thread = std::thread::spawn(move || listener.accept());

        let sockaddr_buf: u32 = 0x1_8000;
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (connect's D0 argument, already in place)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);

        let mut details = Vec::new();
        let mut trace = |event: &crate::dispatch::TraceEvent| {
            if let Some(detail) = &event.detail {
                details.push(detail.clone());
            }
        };
        let mut out = Vec::new();
        rt.run(&mut out, Some(&mut trace))
            .expect("run should succeed");
        let _ = accept_thread.join();

        let connect_detail = details
            .iter()
            .find(|d| d.starts_with("connect ->"))
            .unwrap_or_else(|| panic!("no connect detail among {details:?}"));
        assert!(
            connect_detail.contains(&format!("127.0.0.1:{port}")),
            "{connect_detail:?}"
        );
        assert!(
            connect_detail.ends_with("-> ok") || connect_detail.ends_with("-> in progress"),
            "{connect_detail:?}"
        );
    }

    #[test]
    fn snoop_detail_omits_accept_eagain_but_reports_a_real_failure() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(0)); // D0 = fd (accept's D0 argument)
        push_move_imm_a(&mut words, 0, 0); // addr = NULL, don't care
        words.extend_from_slice(&jsr_disp16_a6(-48)); // accept() on an
        // unbound, unconnected socket -- a real, immediate host error
        // (not EAGAIN), exercising the "real failure" detail branch.
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut details = Vec::new();
        let mut trace = |event: &crate::dispatch::TraceEvent| {
            if let Some(detail) = &event.detail {
                details.push(detail.clone());
            }
        };
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, Some(&mut trace))
            .expect("run should succeed");
        assert_eq!(code, -1);
        assert!(
            details
                .iter()
                .any(|d| d.starts_with("accept") && d.contains("failed")),
            "expected an accept-failed detail among {details:?}"
        );
    }

    #[test]
    fn end_to_end_accept_on_a_nonblocking_listener_with_nothing_pending_is_eagain_not_einprogress()
    {
        // A real regression test: translate_errno once wrongly routed
        // every WouldBlock-kind error (not just connect()'s own
        // "still connecting" signal) through is_connect_in_progress,
        // making this exact scenario report EINPROGRESS(36) instead of
        // the correct EAGAIN(35) -- caught by a real conformance suite
        // (bsdsocktest's "accept(): EWOULDBLOCK when non-blocking, no
        // pending" test), not by this module's own prior (synthetic
        // failure-only) accept coverage. See translate_errno's own doc.
        let sockaddr_buf: u32 = 0x1_8000;
        let nonblock_flag: u32 = 0x1_8100;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(3)); // D3 = fd

        const MOVE_D3_TO_D0: u16 = 0x2003;
        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind(fd, 127.0.0.1:0, 16)

        words.push(MOVE_D3_TO_D0);
        push_move_imm_d(&mut words, 1, 5);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // listen(fd, 5)

        words.push(MOVE_D3_TO_D0);
        push_move_imm_d(&mut words, 1, FIONBIO);
        push_move_imm_a(&mut words, 0, nonblock_flag);
        words.extend_from_slice(&jsr_disp16_a6(-114)); // IoctlSocket(fd, FIONBIO, &1)

        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, 0); // addr = NULL
        words.extend_from_slice(&jsr_disp16_a6(-48)); // accept(fd, NULL, NULL) -> D0
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        );
        mem.write_u32(nonblock_flag, 1);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, EAGAIN, "must be EAGAIN/EWOULDBLOCK, not EINPROGRESS");
    }

    #[test]
    fn end_to_end_ioctlsocket_fionbio_succeeds() {
        let nonblock_flag: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (IoctlSocket's D0 argument)
        push_move_imm_d(&mut words, 1, FIONBIO);
        push_move_imm_a(&mut words, 0, nonblock_flag);
        words.extend_from_slice(&jsr_disp16_a6(-114)); // IoctlSocket() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(nonblock_flag, 1);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "IoctlSocket(FIONBIO) should succeed");
    }

    #[test]
    fn end_to_end_ioctlsocket_unsupported_command_fails_with_eopnotsupp() {
        let arg: u32 = 0x1_9000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        push_move_imm_d(&mut words, 1, 0xDEAD_BEEF); // a bogus ioctl command
        push_move_imm_a(&mut words, 0, arg);
        words.extend_from_slice(&jsr_disp16_a6(-114)); // IoctlSocket() -> D0 = -1
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, EOPNOTSUPP);
    }

    #[test]
    fn end_to_end_socket_base_tag_list_registers_errno_ptr_and_returns_release_string() {
        let errno_addr: u32 = 0x1_8000;
        let release_ptr_out: u32 = 0x1_8100;
        let tags_addr: u32 = 0x1_8200;

        const SBTM_SETVAL_ERRNOLONGPTR: u32 = TAG_USER | (SBTC_ERRNOLONGPTR << 1) | SBTF_SET;
        const SBTM_GETREF_RELEASESTRPTR: u32 = TAG_USER | SBTF_REF | (SBTC_RELEASESTRPTR << 1);

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_addr);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList() -> D0

        // A subsequent failing call (CloseSocket on an unknown fd)
        // should now mirror its errno through the registered pointer.
        push_move_imm_d(&mut words, 0, 999);
        words.extend_from_slice(&jsr_disp16_a6(-120)); // CloseSocket(999) -> D0 = -1
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        // tags[0] = SETVAL(ERRNOLONGPTR), &errno_addr
        mem.write_u32(tags_addr, SBTM_SETVAL_ERRNOLONGPTR);
        mem.write_u32(tags_addr.wrapping_add(4), errno_addr);
        // tags[1] = GETREF(RELEASESTRPTR), &release_ptr_out
        mem.write_u32(tags_addr.wrapping_add(8), SBTM_GETREF_RELEASESTRPTR);
        mem.write_u32(tags_addr.wrapping_add(12), release_ptr_out);
        // tags[2] = TAG_DONE
        mem.write_u32(tags_addr.wrapping_add(16), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "CloseSocket on an unknown fd should still fail");
        assert_eq!(
            rt.memory().read_u32(errno_addr),
            EBADF as u32,
            "SocketBaseTagList's SBTC_ERRNOLONGPTR registration should mirror errno"
        );

        let release_ptr = rt.memory().read_u32(release_ptr_out);
        assert_ne!(
            release_ptr, 0,
            "SBTC_RELEASESTRPTR should report a real string"
        );
        let release_str = crate::guestmem::read_c_string(rt.memory(), release_ptr);
        assert!(!release_str.is_empty());
    }

    #[test]
    fn end_to_end_setsockopt_so_reuseaddr_round_trips_through_getsockopt() {
        let optval: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(4)); // D4 = fd (D3 is setsockopt's own optlen argument)

        const MOVE_D4_TO_D0: u16 = 0x2004; // move.l D4,D0

        // setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &optval(=1), 4)
        words.push(MOVE_D4_TO_D0);
        push_move_imm_d(&mut words, 1, SOL_SOCKET as u32);
        push_move_imm_d(&mut words, 2, SO_REUSEADDR as u32);
        push_move_imm_a(&mut words, 0, optval);
        push_move_imm_d(&mut words, 3, 4);
        words.extend_from_slice(&jsr_disp16_a6(-90)); // setsockopt() -> D0

        // getsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &optval, &optlen)
        words.push(MOVE_D4_TO_D0);
        push_move_imm_d(&mut words, 1, SOL_SOCKET as u32);
        push_move_imm_d(&mut words, 2, SO_REUSEADDR as u32);
        push_move_imm_a(&mut words, 0, optval);
        push_move_imm_a(&mut words, 1, optval); // optlen ptr, unused by this backend
        words.extend_from_slice(&jsr_disp16_a6(-96)); // getsockopt() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(optval, 1); // enable SO_REUSEADDR
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "getsockopt should succeed");
        assert_eq!(
            rt.memory().read_u32(optval),
            1,
            "SO_REUSEADDR should read back as enabled"
        );
    }

    #[test]
    fn end_to_end_getsockopt_so_error_reports_no_error_on_a_healthy_socket() {
        // A blocking connect() (this backend's default -- see the
        // module docs' "Blocking by default" section) reports a failed
        // connection attempt directly through its own return value, not
        // through a separately-pending SO_ERROR (that distinction only
        // applies to a non-blocking connect's later-discovered failure,
        // real BSD semantics this test doesn't need real network
        // failure timing to exercise): a fresh, never-connected socket
        // should simply report "no pending error" (0), deterministically.
        let optval: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (getsockopt's D0 argument)
        push_move_imm_d(&mut words, 1, SOL_SOCKET as u32);
        push_move_imm_d(&mut words, 2, SO_ERROR as u32);
        push_move_imm_a(&mut words, 0, optval);
        push_move_imm_a(&mut words, 1, optval);
        words.extend_from_slice(&jsr_disp16_a6(-96)); // getsockopt(SO_ERROR) -> D0
        words.push(RTS);

        mem_write_optval_and_run(&mut words, optval, 0xDEAD_BEEF, |mem| {
            assert_eq!(
                mem.read_u32(optval),
                0,
                "a fresh socket should report no pending error"
            );
        });
    }

    /// Shared tail for the two option-round-trip tests above: loads
    /// `words`, seeds `optval` with a sentinel, runs to completion, and
    /// hands the caller the guest memory to inspect.
    fn mem_write_optval_and_run(
        words: &mut [u16],
        optval: u32,
        sentinel: u32,
        check: impl FnOnce(&FlatMemory),
    ) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        mem.write_u32(optval, sentinel);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "getsockopt should succeed");
        check(rt.memory());
    }

    #[test]
    fn end_to_end_waitselect_detects_real_udp_readiness() {
        // A fixed port (not ephemeral) so a background host thread can
        // be started *before* the guest program runs -- the whole
        // socket()/bind()/WaitSelect() sequence executes as a single,
        // uninterruptible rt.run() call, so there's no host-side point
        // between "the port is known" and "WaitSelect blocks" to send
        // from. The sender sleeps briefly, then sends, landing the real
        // datagram while WaitSelect's real (2s) poll(2) timeout is
        // still open.
        let port = 58234;
        let sockaddr_buf: u32 = 0x1_8000;
        let readfds: u32 = 0x1_8100;
        let timeout_buf: u32 = 0x1_8200;

        let sender_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind sender");
            sender.send_to(b"hi", ("127.0.0.1", port)).expect("send_to");
        });

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_DGRAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (always 0, first socket)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind(fd, 127.0.0.1:port, 16)

        push_move_imm_d(&mut words, 0, 1); // nfds = fd(0) + 1
        push_move_imm_a(&mut words, 0, readfds);
        push_move_imm_a(&mut words, 1, 0); // writefds = NULL
        push_move_imm_a(&mut words, 2, 0); // exceptfds = NULL
        push_move_imm_a(&mut words, 3, timeout_buf);
        push_move_imm_d(&mut words, 1, 0); // signals = NULL
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        mem.write_u32(readfds, 0b1); // FD_SET(0, &readfds)
        write_past_small_fd_set(&mut mem, readfds);
        write_timeval(
            &mut mem,
            timeout_buf,
            Some(std::time::Duration::from_secs(2)),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        sender_thread.join().unwrap();

        assert!(
            code >= 1,
            "expected at least one ready descriptor, got {code}"
        );
        assert!(
            fd_set_test(rt.memory(), readfds, 0),
            "fd 0 should be marked ready in readfds"
        );
        check_past_small_fd_set(rt.memory(), readfds);
    }

    /// What a program with newlib's `FD_SETSIZE` of 64 has after its
    /// 8-byte `fd_set`, up to this library's 32 bytes: other variables.
    fn write_past_small_fd_set(mem: &mut FlatMemory, fd_set: u32) {
        mem.write_u32(fd_set + 4, 0);
        for i in 8..FD_SET_BYTES {
            mem.write_u8(fd_set + i, 0xA5);
        }
    }

    /// `WaitSelect()` with `nfds` 2 must leave the memory past the first
    /// longword of the set alone.
    fn check_past_small_fd_set(mem: &dyn AddressSpace, fd_set: u32) {
        for i in 8..FD_SET_BYTES {
            assert_eq!(mem.read_u8(fd_set + i), 0xA5, "byte {i} past the fd_set");
        }
    }

    #[test]
    fn end_to_end_waitselect_timeout_returns_zero_when_idle() {
        let sockaddr_buf: u32 = 0x1_8000;
        let readfds: u32 = 0x1_8100;
        let timeout_buf: u32 = 0x1_8200;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind(fd, 127.0.0.1:0, 16)
        // bind() returned 0 in D0, clobbering the fd -- reload it (the
        // first socket of a fresh runtime is always fd 0) so listen()
        // targets the real socket. Without this the socket stays
        // bound-but-not-listening, which Linux's poll(2) reports as
        // POLLHUP ("unconnected TCP socket") and macOS reports as
        // nothing -- a latent bug this test had that only CI's Linux
        // runners caught.
        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_d(&mut words, 1, 1);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // listen(fd, 1)

        push_move_imm_d(&mut words, 0, 1);
        push_move_imm_a(&mut words, 0, readfds);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, timeout_buf);
        push_move_imm_d(&mut words, 1, 0);
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        );
        mem.write_u32(readfds, 0b1);
        write_past_small_fd_set(&mut mem, readfds);
        // A short, real timeout -- nothing will ever connect, so this
        // should genuinely elapse and return 0 (not hang the test).
        write_timeval(
            &mut mem,
            timeout_buf,
            Some(std::time::Duration::from_millis(100)),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "idle listener should time out with 0 ready");
        assert!(!fd_set_test(rt.memory(), readfds, 0), "fd 0 cleared");
        check_past_small_fd_set(rt.memory(), readfds);
    }

    #[test]
    fn end_to_end_waitselect_returns_immediately_for_an_already_pending_signal() {
        use crate::dispatch::EXEC_LIBRARY_BASE;

        let signals_buf: u32 = 0x1_8000;
        const USER_SIGNAL_BIT: u32 = 0x0001_0000; // bit 16, first non-system-reserved bit

        let mut words: Vec<u16> = Vec::new();
        // SetSignal(USER_SIGNAL_BIT, USER_SIGNAL_BIT) via exec.library --
        // marks the signal as already pending before WaitSelect runs.
        words.push(move_imm_to_a(6));
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        push_move_imm_d(&mut words, 0, USER_SIGNAL_BIT);
        push_move_imm_d(&mut words, 1, USER_SIGNAL_BIT);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal()

        words.extend_from_slice(&movea_bsdsocket_base_to_a6());
        push_move_imm_d(&mut words, 0, 0); // nfds = 0 (no sockets to check)
        push_move_imm_a(&mut words, 0, 0);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, 0); // timeout = NULL (would block forever if reached)
        push_move_imm_d(&mut words, 1, signals_buf); // D1 = &signals
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(signals_buf, USER_SIGNAL_BIT); // requested mask
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let task = rt.current_task();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "an already-pending requested signal returns 0 immediately"
        );
        assert_eq!(
            rt.memory().read_u32(signals_buf),
            USER_SIGNAL_BIT,
            "the matched signal bits should be reported back"
        );
        assert_eq!(
            rt.memory().read_u32(task + exectask::TC_SIGRECVD) & USER_SIGNAL_BIT,
            0,
            "the matched signal should be consumed (cleared) from tc_SigRecvd"
        );
    }

    #[test]
    fn end_to_end_waitselect_cut_short_by_a_pending_signal_clears_its_fd_sets() {
        // The autodoc has WaitSelect() replace the sets with the subset of
        // descriptors that are ready, and a user signal with no socket ready
        // return 0: so a program that tests its sets after that return, as
        // bebbosshd's accept loop does, must not find the bits it passed in.
        use crate::dispatch::EXEC_LIBRARY_BASE;
        let signals_buf: u32 = 0x1_8000;
        let readfds: u32 = 0x1_8100;
        const USER_SIGNAL_BIT: u32 = 0x0001_0000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> fd 0
        words.push(move_imm_to_a(6));
        words.push((EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(EXEC_LIBRARY_BASE as u16);
        push_move_imm_d(&mut words, 0, USER_SIGNAL_BIT);
        push_move_imm_d(&mut words, 1, USER_SIGNAL_BIT);
        words.extend_from_slice(&jsr_disp16_a6(-306)); // SetSignal(): pending

        words.extend_from_slice(&movea_bsdsocket_base_to_a6());
        push_move_imm_d(&mut words, 0, 1); // nfds = fd(0) + 1
        push_move_imm_a(&mut words, 0, readfds);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, 0);
        push_move_imm_d(&mut words, 1, signals_buf);
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect() -> 0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(signals_buf, USER_SIGNAL_BIT);
        mem.write_u32(readfds, 0b1); // FD_SET(0, &readfds)
        write_past_small_fd_set(&mut mem, readfds);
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "the pending signal ends the wait with 0");
        assert!(
            !fd_set_test(rt.memory(), readfds, 0),
            "no socket is ready, so its bit is not left in the set"
        );
        check_past_small_fd_set(rt.memory(), readfds);
    }

    /// Runs `socket()` `n` times, then `CloseSocket(close)` if given, then
    /// once more, and returns the last `socket()`'s `D0`.
    fn last_socket_fd(sockets_before: usize, close: Option<u32>) -> i32 {
        let socket = |words: &mut Vec<u16>| {
            push_move_imm_d(words, 0, AF_INET as u32);
            push_move_imm_d(words, 1, SOCK_STREAM as u32);
            push_move_imm_d(words, 2, 0);
            words.extend_from_slice(&jsr_disp16_a6(-30));
        };
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        for _ in 0..sockets_before {
            socket(&mut words);
        }
        if let Some(fd) = close {
            push_move_imm_d(&mut words, 0, fd);
            words.extend_from_slice(&jsr_disp16_a6(-120)); // CloseSocket()
        }
        socket(&mut words);
        words.push(RTS);
        let (code, _) = run_loopback_program(&words, |_| {});
        code
    }

    #[test]
    fn end_to_end_descriptors_are_numbered_from_0_and_reused() {
        // The Roadshow autodoc for getdtablesize(): the table is "numbered
        // with small integers starting at 0".
        assert_eq!(last_socket_fd(0, None), 0, "the first socket is 0");
        assert_eq!(last_socket_fd(1, None), 1, "the second is 1");
        assert_eq!(last_socket_fd(2, Some(0)), 0, "a closed number is reused");
        assert_eq!(last_socket_fd(2, Some(1)), 1);
    }

    #[test]
    fn end_to_end_dup2socket_new_descriptor_can_send_and_recv() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream.write_all(b"hi").expect("write_all");
        });

        let sockaddr_buf: u32 = 0x1_8000;
        let recv_buf: u32 = 0x1_8100;
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0 (== 0, ok)

        push_move_imm_d(&mut words, 0, 0); // old_socket = fd(0), the only socket
        push_move_imm_d(&mut words, 1, 0xFFFF_FFFF); // new_socket = -1 (pick any free fd)
        words.extend_from_slice(&jsr_disp16_a6(-264)); // Dup2Socket() -> D0 = dup fd
        words.push(move_d0_to_d(3)); // D3 = dup fd

        const MOVE_D3_TO_D0: u16 = 0x2003;
        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, recv_buf);
        push_move_imm_d(&mut words, 1, 2);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-78)); // recv(dup fd, buf, 2, 0) -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        accept_thread.join().unwrap();

        assert_eq!(
            code, 2,
            "recv() on the duplicated descriptor should see the real 2 bytes"
        );
        assert_eq!(rt.memory().read_u8(recv_buf), b'h');
        assert_eq!(rt.memory().read_u8(recv_buf + 1), b'i');
    }

    #[test]
    fn end_to_end_dup2socket_specific_target_is_honored() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)

        push_move_imm_d(&mut words, 0, 0); // old_socket = fd(0)
        push_move_imm_d(&mut words, 1, 50); // new_socket = 50 (explicit target)
        words.extend_from_slice(&jsr_disp16_a6(-264)); // Dup2Socket() -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 50, "an explicit target fd should be honored exactly");
    }

    #[test]
    fn end_to_end_dup2socket_unknown_descriptor_fails_with_ebadf() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 99); // old_socket = never opened
        push_move_imm_d(&mut words, 1, 0xFFFF_FFFF);
        words.extend_from_slice(&jsr_disp16_a6(-264)); // Dup2Socket() -> D0 (== -1)
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, EBADF);
    }

    #[test]
    fn end_to_end_vsyslog_formats_message_and_reports_via_call_detail() {
        let msg_buf: u32 = 0x1_8000;
        let str_buf: u32 = 0x1_8100;
        let args_buf: u32 = 0x1_8200;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 6); // pri = LOG_INFO
        push_move_imm_a(&mut words, 0, msg_buf); // msg = "%s"
        push_move_imm_a(&mut words, 1, args_buf); // args
        words.extend_from_slice(&jsr_disp16_a6(-258)); // vsyslog()
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        for (i, b) in b"%s\0".iter().enumerate() {
            mem.write_u8(msg_buf + i as u32, *b);
        }
        for (i, b) in b"canary\0".iter().enumerate() {
            mem.write_u8(str_buf + i as u32, *b);
        }
        mem.write_u32(args_buf, str_buf);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);

        let mut details = Vec::new();
        let mut trace = |event: &crate::dispatch::TraceEvent| {
            if let Some(detail) = &event.detail {
                details.push(detail.clone());
            }
        };
        let mut out = Vec::new();
        rt.run(&mut out, Some(&mut trace))
            .expect("run should succeed");

        assert!(
            details.iter().any(|d| d == "vsyslog(pri=6): canary"),
            "expected a vsyslog detail among {details:?}"
        );
    }

    #[test]
    fn end_to_end_release_socket_family_honestly_fails_without_crashing() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 1); // sock
        push_move_imm_d(&mut words, 1, 42); // id
        words.extend_from_slice(&jsr_disp16_a6(-150)); // ReleaseSocket() -> D0 (== -1)
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, EOPNOTSUPP);
    }

    #[test]
    fn end_to_end_socket_base_tags_get_lazily_allocates_errno_and_herrno_pointers() {
        let errno_out: u32 = 0x1_8000;
        let herrno_out: u32 = 0x1_8100;
        let tags_addr: u32 = 0x1_8200;

        const SBTM_GETREF_ERRNOLONGPTR: u32 = TAG_USER | SBTF_REF | (SBTC_ERRNOLONGPTR << 1);
        const SBTM_GETREF_HERRNOLONGPTR: u32 = TAG_USER | SBTF_REF | (SBTC_HERRNOLONGPTR << 1);

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_addr);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(tags_addr, SBTM_GETREF_ERRNOLONGPTR);
        mem.write_u32(tags_addr.wrapping_add(4), errno_out);
        mem.write_u32(tags_addr.wrapping_add(8), SBTM_GETREF_HERRNOLONGPTR);
        mem.write_u32(tags_addr.wrapping_add(12), herrno_out);
        mem.write_u32(tags_addr.wrapping_add(16), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        assert_ne!(
            rt.memory().read_u32(errno_out),
            0,
            "SBTC_ERRNOLONGPTR GET should hand back a real, valid pointer"
        );
        assert_ne!(
            rt.memory().read_u32(herrno_out),
            0,
            "SBTC_HERRNOLONGPTR GET should hand back a real, valid pointer"
        );
    }

    #[test]
    fn end_to_end_socket_base_tags_dtablesize_round_trips_and_raises_getdtablesize() {
        let before_out: u32 = 0x1_8000;
        let after_out: u32 = 0x1_8100;
        let tags1: u32 = 0x1_8200;
        let tags2: u32 = 0x1_8300;

        const SBTM_GETREF_DTABLESIZE: u32 = TAG_USER | SBTF_REF | (SBTC_DTABLESIZE << 1);
        const SBTM_SETVAL_DTABLESIZE: u32 = TAG_USER | (SBTC_DTABLESIZE << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags1);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // GET before
        push_move_imm_a(&mut words, 0, tags2);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SET 128, then GET after
        words.extend_from_slice(&jsr_disp16_a6(-138)); // getdtablesize() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(tags1, SBTM_GETREF_DTABLESIZE);
        mem.write_u32(tags1.wrapping_add(4), before_out);
        mem.write_u32(tags1.wrapping_add(8), TAG_DONE);
        mem.write_u32(tags2, SBTM_SETVAL_DTABLESIZE);
        mem.write_u32(tags2.wrapping_add(4), 128);
        mem.write_u32(tags2.wrapping_add(8), SBTM_GETREF_DTABLESIZE);
        mem.write_u32(tags2.wrapping_add(12), after_out);
        mem.write_u32(tags2.wrapping_add(16), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        assert!(rt.memory().read_u32(before_out) >= MAX_OPEN_SOCKETS as u32);
        assert!(rt.memory().read_u32(after_out) >= 128);
        assert!(
            code >= 128,
            "getdtablesize() should reflect the SBTC_DTABLESIZE change, got {code}"
        );
    }

    #[test]
    fn end_to_end_socket_base_tags_sigeventmask_and_breakmask_round_trip() {
        let out1: u32 = 0x1_8000;
        let out2: u32 = 0x1_8100;
        let tags: u32 = 0x1_8200;

        const SBTM_SETVAL_SIGEVENTMASK: u32 = TAG_USER | (SBTC_SIGEVENTMASK << 1) | SBTF_SET;
        const SBTM_GETREF_SIGEVENTMASK: u32 = TAG_USER | SBTF_REF | (SBTC_SIGEVENTMASK << 1);
        const SBTM_SETVAL_BREAKMASK: u32 = TAG_USER | (SBTC_BREAKMASK << 1) | SBTF_SET;
        const SBTM_GETREF_BREAKMASK: u32 = TAG_USER | SBTF_REF | (SBTC_BREAKMASK << 1);

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags);
        words.extend_from_slice(&jsr_disp16_a6(-294));
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(tags, SBTM_SETVAL_SIGEVENTMASK);
        mem.write_u32(tags.wrapping_add(4), 0x10000);
        mem.write_u32(tags.wrapping_add(8), SBTM_GETREF_SIGEVENTMASK);
        mem.write_u32(tags.wrapping_add(12), out1);
        mem.write_u32(tags.wrapping_add(16), SBTM_SETVAL_BREAKMASK);
        mem.write_u32(tags.wrapping_add(20), 0x20000);
        mem.write_u32(tags.wrapping_add(24), SBTM_GETREF_BREAKMASK);
        mem.write_u32(tags.wrapping_add(28), out2);
        mem.write_u32(tags.wrapping_add(32), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(rt.memory().read_u32(out1), 0x10000);
        assert_eq!(rt.memory().read_u32(out2), 0x20000);
    }

    #[test]
    fn end_to_end_so_eventmask_fd_read_fires_and_is_consumed_by_getsocketevents() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            std::thread::sleep(std::time::Duration::from_millis(150));
            stream.write_all(b"hi").expect("write_all");
        });

        let sockaddr_buf: u32 = 0x1_8000;
        let eventmask_buf: u32 = 0x1_8100;
        let sigmask_buf: u32 = 0x1_8200;
        let timeout_buf: u32 = 0x1_8300;
        let tags_buf: u32 = 0x1_8400;
        let evmask_out: u32 = 0x1_8500;
        const USER_SIGNAL_BIT: u32 = 0x0001_0000;
        const SBTM_SETVAL_SIGEVENTMASK: u32 = TAG_USER | (SBTC_SIGEVENTMASK << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_buf);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList: arm SIGEVENTMASK

        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0

        push_move_imm_d(&mut words, 0, 0); // fd
        push_move_imm_d(&mut words, 1, SOL_SOCKET as u32);
        push_move_imm_d(&mut words, 2, SO_EVENTMASK as u32);
        push_move_imm_a(&mut words, 0, eventmask_buf);
        push_move_imm_d(&mut words, 3, 4);
        words.extend_from_slice(&jsr_disp16_a6(-90)); // setsockopt(fd, SO_EVENTMASK, FD_READ)

        push_move_imm_d(&mut words, 0, 0); // nfds = 0
        push_move_imm_a(&mut words, 0, 0);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, timeout_buf);
        push_move_imm_d(&mut words, 1, sigmask_buf);
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect()

        push_move_imm_a(&mut words, 0, evmask_out);
        words.extend_from_slice(&jsr_disp16_a6(-300)); // GetSocketEvents() -> D0 (fd), *evmask_out = bits

        push_move_imm_a(&mut words, 0, evmask_out.wrapping_add(4));
        words.extend_from_slice(&jsr_disp16_a6(-300)); // GetSocketEvents() again -> D0 (should be -1)
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        mem.write_u32(eventmask_buf, FD_READ);
        mem.write_u32(sigmask_buf, USER_SIGNAL_BIT);
        write_timeval(
            &mut mem,
            timeout_buf,
            Some(std::time::Duration::from_secs(2)),
        );
        mem.write_u32(tags_buf, SBTM_SETVAL_SIGEVENTMASK);
        mem.write_u32(tags_buf.wrapping_add(4), USER_SIGNAL_BIT);
        mem.write_u32(tags_buf.wrapping_add(8), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        accept_thread.join().unwrap();

        assert_ne!(
            rt.memory().read_u32(evmask_out) & FD_READ,
            0,
            "the first GetSocketEvents() call should report FD_READ"
        );
        assert_eq!(
            code, -1,
            "a second GetSocketEvents() call should see the event already consumed"
        );
        assert_eq!(
            rt.memory().read_u32(evmask_out.wrapping_add(4)),
            0,
            "no data was written for the second (nothing pending) call"
        );
    }

    #[test]
    fn end_to_end_so_eventmask_fd_accept_fires_on_listener() {
        let sockaddr_buf: u32 = 0x1_8000;
        let eventmask_buf: u32 = 0x1_8100;
        let sigmask_buf: u32 = 0x1_8200;
        let timeout_buf: u32 = 0x1_8300;
        let tags_buf: u32 = 0x1_8400;
        let evmask_out: u32 = 0x1_8500;
        const USER_SIGNAL_BIT: u32 = 0x0001_0000;
        const SBTM_SETVAL_SIGEVENTMASK: u32 = TAG_USER | (SBTC_SIGEVENTMASK << 1) | SBTF_SET;
        let port = 58245u16;

        let connect_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect")
        });

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_buf);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // arm SIGEVENTMASK

        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind() -- overwrites D0 with 0
        push_move_imm_d(&mut words, 0, 0); // D0 = fd (0, the only socket) -- reload after bind()
        push_move_imm_d(&mut words, 1, 1);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // listen()

        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_d(&mut words, 1, SOL_SOCKET as u32);
        push_move_imm_d(&mut words, 2, SO_EVENTMASK as u32);
        push_move_imm_a(&mut words, 0, eventmask_buf);
        push_move_imm_d(&mut words, 3, 4);
        words.extend_from_slice(&jsr_disp16_a6(-90)); // setsockopt(fd, SO_EVENTMASK, FD_ACCEPT)

        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_a(&mut words, 0, 0);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, timeout_buf);
        push_move_imm_d(&mut words, 1, sigmask_buf);
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect()

        push_move_imm_a(&mut words, 0, evmask_out);
        words.extend_from_slice(&jsr_disp16_a6(-300)); // GetSocketEvents() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        mem.write_u32(eventmask_buf, FD_ACCEPT);
        mem.write_u32(sigmask_buf, USER_SIGNAL_BIT);
        write_timeval(
            &mut mem,
            timeout_buf,
            Some(std::time::Duration::from_secs(2)),
        );
        mem.write_u32(tags_buf, SBTM_SETVAL_SIGEVENTMASK);
        mem.write_u32(tags_buf.wrapping_add(4), USER_SIGNAL_BIT);
        mem.write_u32(tags_buf.wrapping_add(8), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let _ = connect_thread.join().unwrap();

        assert_eq!(
            code, 0,
            "GetSocketEvents should report the listener's own fd"
        );
        assert_ne!(
            rt.memory().read_u32(evmask_out) & FD_ACCEPT,
            0,
            "FD_ACCEPT should be among the reported bits"
        );
    }

    #[test]
    fn end_to_end_so_eventmask_no_spurious_events_on_idle_socket() {
        let timeout_buf: u32 = 0x1_8100;
        let eventmask_buf: u32 = 0x1_8200;
        let tags_buf: u32 = 0x1_8300;
        let evmask_out: u32 = 0x1_8400;
        const USER_SIGNAL_BIT: u32 = 0x0001_0000;
        const SBTM_SETVAL_SIGEVENTMASK: u32 = TAG_USER | (SBTC_SIGEVENTMASK << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_buf);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // arm SIGEVENTMASK

        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0), never connected

        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_d(&mut words, 1, SOL_SOCKET as u32);
        push_move_imm_d(&mut words, 2, SO_EVENTMASK as u32);
        push_move_imm_a(&mut words, 0, eventmask_buf);
        push_move_imm_d(&mut words, 3, 4);
        words.extend_from_slice(&jsr_disp16_a6(-90)); // setsockopt: arm FD_READ|FD_WRITE|FD_CONNECT

        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_a(&mut words, 0, 0);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, timeout_buf);
        push_move_imm_d(&mut words, 1, 0); // no signal mask -- checking pure poll behavior
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect(), 100ms

        push_move_imm_a(&mut words, 0, evmask_out);
        words.extend_from_slice(&jsr_disp16_a6(-300)); // GetSocketEvents() -> D0 (expect -1)
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(eventmask_buf, FD_READ | FD_WRITE | FD_CONNECT);
        write_timeval(
            &mut mem,
            timeout_buf,
            Some(std::time::Duration::from_millis(100)),
        );
        mem.write_u32(tags_buf, SBTM_SETVAL_SIGEVENTMASK);
        mem.write_u32(tags_buf.wrapping_add(4), USER_SIGNAL_BIT);
        mem.write_u32(tags_buf.wrapping_add(8), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let task = rt.current_task();
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");

        // The mask was armed on the socket (descriptor 0): "no events" is
        // only a result if there was something to report them.
        assert_eq!(
            rt.bsdsocket_state_mut()
                .sockets
                .get(&0)
                .map(|e| e.event_mask),
            Some(FD_READ | FD_WRITE | FD_CONNECT),
            "SO_EVENTMASK armed on the only socket"
        );
        assert_eq!(
            code, -1,
            "no event should ever fire on a never-connected socket"
        );
        assert_eq!(
            rt.memory().read_u32(task + exectask::TC_SIGRECVD) & USER_SIGNAL_BIT,
            0,
            "no spurious signal should be delivered either"
        );
    }

    #[test]
    fn end_to_end_set_socket_signals_shares_state_with_socket_base_tags() {
        let out1: u32 = 0x1_8000;
        let out2: u32 = 0x1_8100;
        let tags: u32 = 0x1_8200;

        const SBTM_GETREF_BREAKMASK: u32 = TAG_USER | SBTF_REF | (SBTC_BREAKMASK << 1);
        const SBTM_GETREF_SIGEVENTMASK: u32 = TAG_USER | SBTF_REF | (SBTC_SIGEVENTMASK << 1);

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 0x1000); // int_mask
        push_move_imm_d(&mut words, 1, 0x2000); // io_mask
        push_move_imm_d(&mut words, 2, 0); // urgent_mask
        words.extend_from_slice(&jsr_disp16_a6(-132)); // SetSocketSignals()

        push_move_imm_a(&mut words, 0, tags);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList: read both back
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(tags, SBTM_GETREF_BREAKMASK);
        mem.write_u32(tags.wrapping_add(4), out1);
        mem.write_u32(tags.wrapping_add(8), SBTM_GETREF_SIGEVENTMASK);
        mem.write_u32(tags.wrapping_add(12), out2);
        mem.write_u32(tags.wrapping_add(16), TAG_DONE);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        assert_eq!(rt.memory().read_u32(out1), 0x1000);
        assert_eq!(rt.memory().read_u32(out2), 0x2000);
    }

    #[test]
    fn end_to_end_getservbyname_http_tcp_resolves_to_port_80() {
        let name_addr: u32 = 0x1_8000;
        let proto_addr: u32 = 0x1_8100;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, name_addr);
        push_move_imm_a(&mut words, 1, proto_addr);
        words.extend_from_slice(&jsr_disp16_a6(-234)); // getservbyname -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, b"http");
        crate::guestmem::write_c_string(&mut mem, proto_addr, b"tcp");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let servent = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(
            servent, 0,
            "\"http\"/\"tcp\" should be a real, well-known service on any real host"
        );
        // s_port holds the plain port number (m68k's own ntohs() is a
        // no-op there -- see getservbyname_handler's doc for the real
        // byte-order bug this guards against), so no decode needed here.
        assert_eq!(rt.memory().read_u32(servent + 8), 80);
    }

    #[test]
    fn end_to_end_getservbyport_21_tcp_resolves_to_ftp() {
        let proto_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        // A real m68k caller's own htons(21) is a no-op (m68k is
        // big-endian) -- this backend receives the plain port number 21
        // directly, matching what getservbyport_handler's own doc says
        // to expect.
        push_move_imm_d(&mut words, 0, 21);
        push_move_imm_a(&mut words, 0, proto_addr);
        words.extend_from_slice(&jsr_disp16_a6(-240)); // getservbyport -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, proto_addr, b"tcp");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let servent = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(
            servent, 0,
            "port 21/\"tcp\" should be a real, well-known service on any real host"
        );
        let name_ptr = rt.memory().read_u32(servent);
        let name = crate::guestmem::read_c_string(rt.memory(), name_ptr);
        assert_eq!(name.to_ascii_lowercase(), b"ftp");
    }

    #[test]
    fn end_to_end_getprotobyname_tcp_resolves_to_protocol_6() {
        let name_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, name_addr);
        words.extend_from_slice(&jsr_disp16_a6(-246)); // getprotobyname -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, b"tcp");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let protoent = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(protoent, 0, "\"tcp\" should be a real, well-known protocol");
        assert_eq!(rt.memory().read_u32(protoent + 8), 6, "p_proto");
    }

    #[test]
    fn end_to_end_gethostname_retrieves_a_real_non_empty_name() {
        let buf: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, buf);
        push_move_imm_d(&mut words, 0, 256);
        words.extend_from_slice(&jsr_disp16_a6(-282)); // gethostname -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "gethostname should succeed on any real host");
        let name = crate::guestmem::read_c_string(rt.memory(), buf);
        assert!(
            !name.is_empty(),
            "a real host always has a non-empty hostname"
        );
    }

    #[test]
    fn end_to_end_gethostid_runs_and_returns_the_real_host_value() {
        // Not asserted non-zero: a real host's own gethostid() (this
        // backend's own `libc::gethostid` passthrough) legitimately
        // returns 0 on a machine that never had one configured (true on
        // this project's own macOS dev host) -- this test only confirms
        // the real host call round-trips into D0 without crashing.
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-288)); // gethostid -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let host_id = unsafe { libc::gethostid() } as i32;
        assert_eq!(
            code, host_id,
            "should mirror the real host's own gethostid()"
        );
    }

    #[test]
    fn end_to_end_inet_lnaof_netof_makeaddr_round_trip_class_a() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 0x0a01_0203); // 10.1.2.3
        words.extend_from_slice(&jsr_disp16_a6(-186)); // Inet_LnaOf -> D0
        words.push(move_d0_to_d(3)); // D3 = host part

        push_move_imm_d(&mut words, 0, 0x0a01_0203);
        words.extend_from_slice(&jsr_disp16_a6(-192)); // Inet_NetOf -> D0
        words.push(move_d0_to_d(4)); // D4 = net part

        const MOVE_D4_TO_D0: u16 = 0x2004;
        const MOVE_D3_TO_D1: u16 = 0x2203;
        words.push(MOVE_D4_TO_D0);
        words.push(MOVE_D3_TO_D1);
        words.extend_from_slice(&jsr_disp16_a6(-198)); // Inet_MakeAddr(net, host) -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_eq!(
            code, 0x0a01_0203,
            "Inet_MakeAddr(NetOf(x), LnaOf(x)) should round-trip to x"
        );
    }

    #[test]
    fn end_to_end_inet_lnaof_extracts_class_a_host_part() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 0x0a01_0203); // 10.1.2.3
        words.extend_from_slice(&jsr_disp16_a6(-186)); // Inet_LnaOf -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_eq!(code, 0x01_0203);
    }

    #[test]
    fn end_to_end_inet_netof_extracts_class_a_net_part() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 0x0a01_0203); // 10.1.2.3
        words.extend_from_slice(&jsr_disp16_a6(-192)); // Inet_NetOf -> D0
        words.push(RTS);

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_eq!(code, 0x0a);
    }

    #[test]
    fn end_to_end_sendmsg_recvmsg_scatter_gather_round_trip() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 100];
            stream.read_exact(&mut buf).expect("read_exact");
            buf
        });

        let sockaddr_buf: u32 = 0x1_8000;
        let send_data: u32 = 0x1_8100; // 100 bytes
        let send_msg: u32 = 0x1_8200; // struct msghdr (28 bytes)
        let send_iov: u32 = 0x1_8300; // 3 iovec entries (50+30+20 = 100)

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0

        push_move_imm_d(&mut words, 0, 0); // fd
        push_move_imm_a(&mut words, 0, send_msg);
        push_move_imm_d(&mut words, 1, 0); // flags
        words.extend_from_slice(&jsr_disp16_a6(-270)); // sendmsg() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        let pattern: Vec<u8> = (0..100).map(|i| (i * 3 + 7) as u8).collect();
        for (i, &b) in pattern.iter().enumerate() {
            mem.write_u8(send_data + i as u32, b);
        }
        // struct msghdr: msg_name=0, msg_namelen=0, msg_iov, msg_iovlen=3,
        // msg_control=0, msg_controllen=0, msg_flags=0
        mem.write_u32(send_msg, 0);
        mem.write_u32(send_msg + 4, 0);
        mem.write_u32(send_msg + 8, send_iov);
        mem.write_u32(send_msg + 12, 3);
        mem.write_u32(send_msg + 16, 0);
        mem.write_u32(send_msg + 20, 0);
        mem.write_u32(send_msg + 24, 0);
        // 3 iovecs: 50 + 30 + 20 = 100 bytes, into the same send_data buffer
        mem.write_u32(send_iov, send_data);
        mem.write_u32(send_iov + 4, 50);
        mem.write_u32(send_iov + 8, send_data + 50);
        mem.write_u32(send_iov + 12, 30);
        mem.write_u32(send_iov + 16, send_data + 80);
        mem.write_u32(send_iov + 20, 20);

        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let received = accept_thread.join().unwrap();

        assert_eq!(code, 100, "sendmsg() should report all 100 bytes sent");
        assert_eq!(
            received.to_vec(),
            pattern,
            "the real host peer should see the gathered bytes, in order"
        );
    }

    #[test]
    fn end_to_end_recvmsg_scatters_across_multiple_iovecs() {
        let sender = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = sender.local_addr().unwrap().port();
        let pattern: Vec<u8> = (0..100).map(|i| (i * 5 + 3) as u8).collect();
        let pattern_for_thread = pattern.clone();
        let send_thread = std::thread::spawn(move || {
            let (mut stream, _) = sender.accept().expect("accept");
            stream.write_all(&pattern_for_thread).expect("write_all");
        });

        let sockaddr_buf: u32 = 0x1_8000;
        let recv_data: u32 = 0x1_8100; // 100 bytes, scattered across 3 iovecs
        let recv_msg: u32 = 0x1_8200;
        let recv_iov: u32 = 0x1_8300;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0

        push_move_imm_d(&mut words, 0, 0); // fd
        push_move_imm_a(&mut words, 0, recv_msg);
        push_move_imm_d(&mut words, 1, 0); // flags
        words.extend_from_slice(&jsr_disp16_a6(-276)); // recvmsg() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        mem.write_u32(recv_msg, 0);
        mem.write_u32(recv_msg + 4, 0);
        mem.write_u32(recv_msg + 8, recv_iov);
        mem.write_u32(recv_msg + 12, 3);
        mem.write_u32(recv_msg + 16, 0);
        mem.write_u32(recv_msg + 20, 0);
        mem.write_u32(recv_msg + 24, 0xDEAD_BEEF); // should be overwritten with 0
        mem.write_u32(recv_iov, recv_data);
        mem.write_u32(recv_iov + 4, 50);
        mem.write_u32(recv_iov + 8, recv_data + 50);
        mem.write_u32(recv_iov + 12, 30);
        mem.write_u32(recv_iov + 16, recv_data + 80);
        mem.write_u32(recv_iov + 20, 20);

        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        send_thread.join().unwrap();

        assert_eq!(code, 100, "recvmsg() should report all 100 bytes received");
        let mem = rt.memory();
        let scattered: Vec<u8> = (0..100).map(|i| mem.read_u8(recv_data + i)).collect();
        assert_eq!(
            scattered, pattern,
            "bytes should land in guest memory in the same order, across iovec boundaries"
        );
        assert_eq!(
            mem.read_u32(recv_msg + 24),
            0,
            "msg_flags should be cleared"
        );
    }

    #[test]
    fn end_to_end_inet_network_parses_dotted_decimal() {
        let cp_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, cp_addr);
        words.extend_from_slice(&jsr_disp16_a6(-204)); // inet_network -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, cp_addr, b"10.0.0.0");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_eq!(code, 0x0a00_0000);
    }

    /// Runs `inet_addr` (`-180`) or `inet_network` (`-204`) on `text` in a
    /// guest and returns `D0`; with `None`, on a `NULL` pointer.
    fn inet_text_call(lvo: i32, text: Option<&[u8]>) -> u32 {
        let cp_addr: u32 = 0x1_8000;
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, if text.is_some() { cp_addr } else { 0 });
        words.extend_from_slice(&jsr_disp16_a6(lvo));
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        if let Some(text) = text {
            crate::guestmem::write_c_string(&mut mem, cp_addr, text);
        }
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed") as u32
    }

    #[test]
    fn end_to_end_inet_addr_takes_the_4_3bsd_forms() {
        // AmiNetXDuo's inet_addr() reads what inet_aton() does.
        for (text, expected) in [
            ("127.0.0.1", 0x7F00_0001),
            ("0x7f.1", 0x7F00_0001),
            ("0177.0.0.1", 0x7F00_0001),
            ("10.1.2", 0x0A01_0002),
            ("4294967295", 0xFFFF_FFFF),
            ("1.2.3.256", 0xFFFF_FFFF),
            ("4294967296", 0xFFFF_FFFF),
            ("localhost", 0xFFFF_FFFF),
            ("", 0xFFFF_FFFF),
        ] {
            assert_eq!(
                inet_text_call(-180, Some(text.as_bytes())),
                expected,
                "inet_addr({text:?})"
            );
        }
        assert_eq!(inet_text_call(-180, None), 0xFFFF_FFFF, "a NULL string");
    }

    #[test]
    fn end_to_end_inet_network_packs_each_part_as_a_byte() {
        // 4.3BSD: the parts are the bytes of the network number,
        // right-aligned, where inet_addr() would fill the host part.
        for (text, expected) in [
            ("10.0.0.0", 0x0A00_0000),
            ("192.168.1", 0x00C0_A801),
            ("10.1", 0x0000_0A01),
            ("10", 0x0000_000A),
            ("0x7f.1", 0x0000_7F01),
            ("10.511", 0xFFFF_FFFF),
            ("256", 0xFFFF_FFFF),
            ("1.2.3.4.5", 0xFFFF_FFFF),
            ("net", 0xFFFF_FFFF),
        ] {
            assert_eq!(
                inet_text_call(-204, Some(text.as_bytes())),
                expected,
                "inet_network({text:?})"
            );
        }
        assert_eq!(inet_text_call(-204, None), 0xFFFF_FFFF, "a NULL string");
    }

    #[test]
    fn inet_network_parser_rejects_a_part_wider_than_a_byte() {
        // Where inet_aton() lets the last part be as wide as the bytes the
        // others leave: "10.511" is the address 10.0.1.255, no network.
        assert_eq!(parse_inet_aton(b"10.511"), Some(0x0A00_01FF));
        assert_eq!(parse_inet_network(b"10.511"), None);
        assert_eq!(parse_inet_aton(b"256"), Some(0x100));
        assert_eq!(parse_inet_network(b"256"), None);
        assert_eq!(parse_inet_network(b"255.255.255.255"), Some(0xFFFF_FFFF));
        assert_eq!(parse_inet_network(b"1.2.3.4.5"), None);
        assert_eq!(parse_inet_network(b""), None);
    }

    #[test]
    fn end_to_end_set_errno_ptr_honors_byte_and_word_sizes() {
        let byte_out: u32 = 0x1_8000;
        let word_out: u32 = 0x1_8100;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, byte_out);
        push_move_imm_d(&mut words, 0, 1); // size = 1 (BYTE)
        words.extend_from_slice(&jsr_disp16_a6(-168)); // SetErrnoPtr(&byte_out, 1)
        push_move_imm_d(&mut words, 0, 999); // an fd that was never opened
        words.extend_from_slice(&jsr_disp16_a6(-120)); // CloseSocket(999) -- fails, sets errno

        push_move_imm_a(&mut words, 0, word_out);
        push_move_imm_d(&mut words, 0, 2); // size = 2 (WORD)
        words.extend_from_slice(&jsr_disp16_a6(-168)); // SetErrnoPtr(&word_out, 2)
        push_move_imm_d(&mut words, 0, 999);
        words.extend_from_slice(&jsr_disp16_a6(-120)); // CloseSocket(999) again
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u8(byte_out, 0);
        mem.write_u16(word_out, 0);
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        assert_ne!(
            rt.memory().read_u8(byte_out),
            0,
            "a 1-byte SetErrnoPtr variable should be mirrored on failure"
        );
        assert_ne!(
            rt.memory().read_u16(word_out),
            0,
            "a 2-byte SetErrnoPtr variable should be mirrored on failure"
        );
    }

    #[test]
    fn end_to_end_ioctlsocket_fionread_reports_real_pending_bytes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            std::thread::sleep(std::time::Duration::from_millis(150));
            stream.write_all(b"hello world").expect("write_all");
        });

        let sockaddr_buf: u32 = 0x1_8000;
        let nbytes_buf: u32 = 0x1_8100;
        let readfds: u32 = 0x1_8200;
        let timeout_buf: u32 = 0x1_8300;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0

        // A real, blocking WaitSelect on the socket's own readfds --
        // guarantees the peer's real write() has actually landed before
        // FIONREAD is queried, without any misplaced host-side sleep
        // (a host `std::thread::sleep` between instruction-builder calls
        // only delays *building* the guest program, not the guest's own
        // execution, since the whole program runs as a single atomic
        // rt.run() call).
        push_move_imm_d(&mut words, 0, 1); // nfds = fd(0) + 1
        push_move_imm_a(&mut words, 0, readfds);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, timeout_buf);
        push_move_imm_d(&mut words, 1, 0);
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect()

        push_move_imm_d(&mut words, 0, 0); // fd
        push_move_imm_d(&mut words, 1, FIONREAD);
        push_move_imm_a(&mut words, 0, nbytes_buf);
        words.extend_from_slice(&jsr_disp16_a6(-114)); // IoctlSocket() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        mem.write_u32(readfds, 0b1); // FD_SET(0, &readfds)
        write_past_small_fd_set(&mut mem, readfds);
        write_timeval(
            &mut mem,
            timeout_buf,
            Some(std::time::Duration::from_secs(2)),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        accept_thread.join().unwrap();

        assert_eq!(code, 0, "IoctlSocket(FIONREAD) should succeed");
        assert_eq!(
            rt.memory().read_u32(nbytes_buf),
            11,
            "should report the real 11 pending bytes (\"hello world\")"
        );
    }

    #[test]
    fn end_to_end_recv_msg_peek_does_not_consume() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a real listener");
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream.write_all(b"hi").expect("write_all");
            std::thread::sleep(std::time::Duration::from_millis(200));
        });

        let sockaddr_buf: u32 = 0x1_8000;
        let peek_buf: u32 = 0x1_8100;
        let recv_buf: u32 = 0x1_8200;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd (0)
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0

        push_move_imm_d(&mut words, 0, 0); // fd
        push_move_imm_a(&mut words, 0, peek_buf);
        push_move_imm_d(&mut words, 1, 2); // len
        push_move_imm_d(&mut words, 2, MSG_PEEK as u32); // flags
        words.extend_from_slice(&jsr_disp16_a6(-78)); // recv(MSG_PEEK) -> D0

        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_a(&mut words, 0, recv_buf);
        push_move_imm_d(&mut words, 1, 2);
        push_move_imm_d(&mut words, 2, 0); // flags = 0 (ordinary consuming recv)
        words.extend_from_slice(&jsr_disp16_a6(-78)); // recv() -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        write_sockaddr_in(
            &mut mem,
            sockaddr_buf,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        );
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        accept_thread.join().unwrap();

        assert_eq!(
            code, 2,
            "the ordinary recv() after peeking should still see both bytes"
        );
        let mem = rt.memory();
        assert_eq!(mem.read_u8(peek_buf), b'h');
        assert_eq!(mem.read_u8(peek_buf + 1), b'i');
        assert_eq!(
            (mem.read_u8(recv_buf), mem.read_u8(recv_buf + 1)),
            (b'h', b'i'),
            "MSG_PEEK must not have consumed the bytes -- the real recv() sees them too"
        );
    }

    #[test]
    fn end_to_end_getnetbyname_and_getnetbyaddr_honestly_return_null_without_crashing() {
        let name_addr: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, name_addr);
        words.extend_from_slice(&jsr_disp16_a6(-222)); // getnetbyname -> D0 (== 0, not checked
        // separately -- getnetbyaddr's own D0 result below is this
        // test's final assertion, and both share one handler shape)

        push_move_imm_d(&mut words, 0, 0x7f00_0001);
        push_move_imm_d(&mut words, 1, AF_INET as u32);
        words.extend_from_slice(&jsr_disp16_a6(-228)); // getnetbyaddr -> D0
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        crate::guestmem::write_c_string(&mut mem, name_addr, b"loopback");
        let load_end = entry + 0x400;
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "getnetbyaddr should honestly report NULL rather than crashing"
        );
    }

    #[test]
    fn lowest_free_fd_reuses_closed_descriptor_numbers_363() {
        let mut state = BsdSocketState::new();
        let sock = || Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
        for fd in 0..=2 {
            state.sockets.insert(fd, SocketEntry::new(sock()));
        }
        assert_eq!(state.lowest_free_fd(), Some(3));
        state.sockets.remove(&1);
        assert_eq!(
            state.lowest_free_fd(),
            Some(1),
            "a closed fd number is reused"
        );
        state.sockets.clear();
        assert_eq!(state.lowest_free_fd(), Some(0));
    }

    fn run_waitselect_program(words: &[u16], mem: FlatMemory) -> Result<i32, String> {
        let entry = TRAP_TABLE_END;
        let mut mem = mem;
        load_words(&mut mem, entry, words);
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
        rt.enable_bsdsocket(NetAccess::Host);
        let mut out = Vec::new();
        rt.run(&mut out, None).map_err(|e| e.to_string())
    }

    #[test]
    fn waitselect_with_nothing_to_wait_for_fails_loudly_instead_of_hanging_363() {
        // No fds, NULL timeout, no signal mask: nothing could ever end
        // the call, which used to be `poll(.., -1)` forever.
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_a(&mut words, 0, 0);
        push_move_imm_a(&mut words, 1, 0);
        push_move_imm_a(&mut words, 2, 0);
        push_move_imm_a(&mut words, 3, 0);
        push_move_imm_d(&mut words, 1, 0);
        words.extend_from_slice(&jsr_disp16_a6(-126)); // WaitSelect
        words.push(RTS);
        let err = run_waitselect_program(&words, FlatMemory::new(0x2_0000)).unwrap_err();
        assert!(err.contains("would block forever"), "{err}");
    }

    #[test]
    fn dup2socket_past_the_descriptor_table_is_ebadf_363() {
        // Dup2Socket(s, 0x7FFFFFFF) used to wrap the fd counter onto a
        // live descriptor; a real dup2() past the table size is EBADF.
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> fd 0
        push_move_imm_d(&mut words, 0, 0);
        push_move_imm_d(&mut words, 1, 0x7FFF_FFFF);
        words.extend_from_slice(&jsr_disp16_a6(-264)); // Dup2Socket
        words.push(RTS);
        let code = run_waitselect_program(&words, FlatMemory::new(0x2_0000)).unwrap();
        assert_eq!(code, -1);
    }

    #[test]
    fn descriptor_numbers_stay_below_the_table_and_the_fd_set_size_363() {
        let sock = || Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
        // Fds 0..=63 fill a 64-entry table: the next must be EMFILE, not
        // fd 64 (which Dup2Socket would then refuse as EBADF).
        let mut state = BsdSocketState::new();
        for fd in 0..64 {
            state.sockets.insert(fd, SocketEntry::new(sock()));
        }
        assert_eq!(state.lowest_free_fd(), None);
        // A raised table size never hands out an fd a 256-bit fd_set
        // can't name, so WaitSelect can always report it.
        state.dtablesize = 300;
        assert_eq!(state.fd_limit(), 256);
        assert_eq!(state.lowest_free_fd(), Some(64));
    }

    fn loopback_state() -> BsdSocketState {
        let mut state = BsdSocketState::new();
        state.set_access(NetAccess::Loopback);
        state
    }

    #[test]
    fn loopback_binds_inaddr_any_to_127_0_0_1_and_refuses_other_addresses() {
        let state = loopback_state();
        let any = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 1234);
        let lo = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 80);
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 2), 80);
        assert_eq!(
            state.bind_address(any),
            Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234))
        );
        assert_eq!(state.bind_address(lo), Ok(lo));
        assert_eq!(state.bind_address(lan), Err(EADDRNOTAVAIL));
        // The host's network: every address as it is.
        assert_eq!(BsdSocketState::new().bind_address(any), Ok(any));
        assert_eq!(BsdSocketState::new().bind_address(lan), Ok(lan));
    }

    #[test]
    fn loopback_reaches_only_127_0_0_0_8() {
        let state = loopback_state();
        let lo = SocketAddrV4::new(Ipv4Addr::new(127, 1, 2, 3), 7);
        let remote = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 7);
        assert_eq!(state.destination(lo), Ok(lo));
        assert_eq!(
            state.destination(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 7)),
            Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7))
        );
        assert_eq!(state.destination(remote), Err(ENETUNREACH));
        assert_eq!(BsdSocketState::new().destination(remote), Ok(remote));
    }

    #[test]
    fn loopback_host_table_has_localhost_and_loopback_only() {
        assert_eq!(
            loopback_host_by_name("localhost"),
            Ok((Some("localhost"), Ipv4Addr::LOCALHOST))
        );
        assert_eq!(
            loopback_host_by_name("LoopBack"),
            Ok((Some("localhost"), Ipv4Addr::LOCALHOST))
        );
        assert_eq!(
            loopback_host_by_name("192.0.2.1"),
            Ok((None, Ipv4Addr::new(192, 0, 2, 1)))
        );
        assert_eq!(loopback_host_by_name("example.com"), Err(TRY_AGAIN));
    }

    /// Runs `words` with a loopback-only bsdsocket.library, after `setup`
    /// filled guest memory.
    fn run_loopback_program(
        words: &[u16],
        setup: impl FnOnce(&mut FlatMemory),
    ) -> (i32, Runtime<M68kCpu>) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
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
        rt.enable_bsdsocket(NetAccess::Loopback);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        (code, rt)
    }

    #[test]
    fn end_to_end_loopback_bind_of_inaddr_any_listens_on_127_0_0_1() {
        let sockaddr_buf: u32 = 0x1_8000;
        const MOVE_D3_TO_D0: u16 = 0x2003; // move.l D3,D0

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_DGRAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(3));
        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind(INADDR_ANY:0)
        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_a(&mut words, 1, sockaddr_buf);
        words.extend_from_slice(&jsr_disp16_a6(-102)); // getsockname() -> D0
        words.push(RTS);

        let (code, rt) = run_loopback_program(&words, |mem| {
            write_sockaddr_in(
                mem,
                sockaddr_buf,
                SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
            );
        });
        assert_eq!(code, 0, "bind and getsockname should succeed");
        assert_eq!(
            *read_sockaddr_in(rt.memory(), sockaddr_buf).ip(),
            Ipv4Addr::LOCALHOST,
            "INADDR_ANY must not reach the host's other interfaces"
        );
    }

    #[test]
    fn end_to_end_loopback_connect_off_127_0_0_0_8_fails_with_enetunreach() {
        let sockaddr_buf: u32 = 0x1_8000;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, SOCK_STREAM as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // connect() -> D0 = -1
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        // TEST-NET-1 (RFC 5737): never a real host.
        let (code, _) = run_loopback_program(&words, |mem| {
            write_sockaddr_in(
                mem,
                sockaddr_buf,
                SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80),
            );
        });
        assert_eq!(code, ENETUNREACH);
    }

    #[test]
    fn end_to_end_loopback_gethostbyname_asks_no_name_server() {
        let name_addr: u32 = 0x1_8000;
        let herrno_addr: u32 = 0x1_8100;
        let tags_addr: u32 = 0x1_8200;
        const SBTM_SETVAL_HERRNOLONGPTR: u32 = TAG_USER | (SBTC_HERRNOLONGPTR << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_addr);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList() -> D0
        push_move_imm_a(&mut words, 0, name_addr);
        words.extend_from_slice(&jsr_disp16_a6(-210)); // gethostbyname -> D0
        words.push(RTS);

        // A name the host resolves, but a stack with no name server can't.
        let (code, rt) = run_loopback_program(&words, |mem| {
            crate::guestmem::write_c_string(mem, name_addr, b"example.com");
            mem.write_u32(tags_addr, SBTM_SETVAL_HERRNOLONGPTR);
            mem.write_u32(tags_addr.wrapping_add(4), herrno_addr);
            mem.write_u32(tags_addr.wrapping_add(8), TAG_DONE);
        });
        assert_eq!(code, 0, "gethostbyname should return NULL");
        assert_eq!(rt.memory().read_u32(herrno_addr), TRY_AGAIN as u32);
    }

    const MOVE_D3_TO_D0: u16 = 0x2003; // move.l D3,D0

    /// The start of a program: `socket(AF_INET, type, 0)`, its fd in D3.
    fn socket_into_d3(type_: i32) -> Vec<u16> {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_d(&mut words, 1, type_ as u32);
        push_move_imm_d(&mut words, 2, 0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // socket() -> D0 = fd
        words.push(move_d0_to_d(3));
        words
    }

    /// `getsockname(Dfd_reg, sockaddr_buf, sockaddr_buf)`, then `rts`.
    fn getsockname_and_return(words: &mut Vec<u16>, fd_reg: u16, sockaddr_buf: u32) {
        words.push(fd_reg); // move.l Dn,D0
        push_move_imm_a(words, 0, sockaddr_buf);
        push_move_imm_a(words, 1, sockaddr_buf);
        words.extend_from_slice(&jsr_disp16_a6(-102)); // getsockname() -> D0
        words.push(RTS);
    }

    /// `sendto(D4, to_buf, 4, 0, to_buf, 16)`: the datagram is the first
    /// bytes of the address itself. The fd is in D4 because `tolen` takes
    /// D3.
    fn sendto_d4(words: &mut Vec<u16>, to_buf: u32) {
        const MOVE_D4_TO_D0: u16 = 0x2004;
        words.push(MOVE_D4_TO_D0);
        push_move_imm_a(words, 0, to_buf);
        push_move_imm_d(words, 1, 4);
        push_move_imm_d(words, 2, 0);
        push_move_imm_a(words, 1, to_buf);
        push_move_imm_d(words, 3, 16);
        words.extend_from_slice(&jsr_disp16_a6(-60)); // sendto() -> D0
    }

    #[test]
    fn end_to_end_loopback_listen_without_bind_listens_on_127_0_0_1() {
        let sockaddr_buf: u32 = 0x1_8000;

        let mut words = socket_into_d3(SOCK_STREAM);
        words.push(MOVE_D3_TO_D0);
        push_move_imm_d(&mut words, 1, 1);
        words.extend_from_slice(&jsr_disp16_a6(-42)); // listen(fd, 1)
        getsockname_and_return(&mut words, MOVE_D3_TO_D0, sockaddr_buf);

        let (code, rt) = run_loopback_program(&words, |_| {});
        assert_eq!(code, 0, "listen and getsockname should succeed");
        let bound = read_sockaddr_in(rt.memory(), sockaddr_buf);
        assert_eq!(*bound.ip(), Ipv4Addr::LOCALHOST, "not the wildcard address");
        assert_ne!(bound.port(), 0);
    }

    #[test]
    fn end_to_end_loopback_sendto_without_bind_sends_from_127_0_0_1() {
        let sockaddr_buf: u32 = 0x1_8000;
        let to_buf: u32 = 0x1_8100;

        let mut words = socket_into_d3(SOCK_DGRAM);
        words.push(0x2803); // move.l D3,D4
        sendto_d4(&mut words, to_buf);
        getsockname_and_return(&mut words, 0x2004, sockaddr_buf); // move.l D4,D0

        // The discard port: a datagram to it needs no listener.
        let (code, rt) = run_loopback_program(&words, |mem| {
            write_sockaddr_in(mem, to_buf, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9));
        });
        assert_eq!(code, 0, "sendto and getsockname should succeed");
        assert_eq!(
            *read_sockaddr_in(rt.memory(), sockaddr_buf).ip(),
            Ipv4Addr::LOCALHOST,
            "not the wildcard address"
        );
    }

    #[test]
    fn end_to_end_loopback_sendto_off_127_0_0_0_8_fails_with_enetunreach() {
        let to_buf: u32 = 0x1_8100;

        let mut words = socket_into_d3(SOCK_DGRAM);
        words.push(0x2803); // move.l D3,D4
        sendto_d4(&mut words, to_buf); // -> D0 = -1
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let (code, _) = run_loopback_program(&words, |mem| {
            write_sockaddr_in(
                mem,
                to_buf,
                SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9),
            );
        });
        assert_eq!(code, ENETUNREACH);
    }

    #[test]
    fn end_to_end_loopback_bind_off_127_0_0_0_8_fails_with_eaddrnotavail() {
        let sockaddr_buf: u32 = 0x1_8000;

        let mut words = socket_into_d3(SOCK_DGRAM);
        words.push(MOVE_D3_TO_D0);
        push_move_imm_a(&mut words, 0, sockaddr_buf);
        push_move_imm_d(&mut words, 1, 16);
        words.extend_from_slice(&jsr_disp16_a6(-36)); // bind() -> D0 = -1
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        let (code, _) = run_loopback_program(&words, |mem| {
            write_sockaddr_in(
                mem,
                sockaddr_buf,
                SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 0),
            );
        });
        assert_eq!(code, EADDRNOTAVAIL);
    }

    /// Runs `gethostbyaddr(addr, 4, AF_INET)` in loopback mode: its result,
    /// the runtime, and the `h_errno` it left.
    fn loopback_gethostbyaddr(addr: Ipv4Addr) -> (u32, Runtime<M68kCpu>, u32) {
        let addr_buf: u32 = 0x1_8000;
        let herrno_addr: u32 = 0x1_8100;
        let tags_addr: u32 = 0x1_8200;
        const SBTM_SETVAL_HERRNOLONGPTR: u32 = TAG_USER | (SBTC_HERRNOLONGPTR << 1) | SBTF_SET;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags_addr);
        words.extend_from_slice(&jsr_disp16_a6(-294)); // SocketBaseTagList() -> D0
        push_move_imm_a(&mut words, 0, addr_buf);
        push_move_imm_d(&mut words, 0, 4);
        push_move_imm_d(&mut words, 1, AF_INET as u32);
        words.extend_from_slice(&jsr_disp16_a6(-216)); // gethostbyaddr -> D0
        words.push(RTS);

        let (hostent, rt) = run_loopback_program(&words, |mem| {
            mem.write_u32(addr_buf, u32::from(addr));
            mem.write_u32(tags_addr, SBTM_SETVAL_HERRNOLONGPTR);
            mem.write_u32(tags_addr.wrapping_add(4), herrno_addr);
            mem.write_u32(tags_addr.wrapping_add(8), TAG_DONE);
        });
        let herrno = rt.memory().read_u32(herrno_addr);
        (hostent as u32, rt, herrno)
    }

    #[test]
    fn end_to_end_loopback_gethostbyaddr_knows_only_127_0_0_1() {
        let (hostent, rt, _) = loopback_gethostbyaddr(Ipv4Addr::LOCALHOST);
        assert_ne!(hostent, 0);
        let name_ptr = rt.memory().read_u32(hostent);
        assert_eq!(
            crate::guestmem::read_c_string(rt.memory(), name_ptr),
            b"localhost"
        );

        let (hostent, _, herrno) = loopback_gethostbyaddr(Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(hostent, 0);
        assert_eq!(herrno, TRY_AGAIN as u32);
    }

    #[test]
    fn inet_aton_takes_the_4_3bsd_forms() {
        let parse = |s: &str| parse_inet_aton(s.as_bytes());
        assert_eq!(parse("127.0.0.1"), Some(0x7F00_0001));
        assert_eq!(parse("0177.0.0.1"), Some(0x7F00_0001), "octal part");
        assert_eq!(parse("0x7f.1"), Some(0x7F00_0001), "hex part, a.b form");
        assert_eq!(parse("10.1.2"), Some(0x0A01_0002), "a.b.c form");
        assert_eq!(
            parse("4294967295"),
            Some(0xFFFF_FFFF),
            "one part, all 32 bits"
        );
        assert_eq!(parse("0"), Some(0));
        for bad in [
            "",
            "4294967296",
            "0x100000000",
            "1.2.3.256",
            "256.1",
            "1.0x1000000",
            "1.2.3.4.5",
            "08",
            "0x",
            "1.",
            ".1",
            "1.2.3.4 ",
            "a.b.c.d",
        ] {
            assert_eq!(parse(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn inet_pton4_takes_only_four_decimal_parts() {
        let parse = |s: &str| parse_inet_pton4(s.as_bytes());
        assert_eq!(parse("192.0.2.1"), Some(0xC000_0201));
        assert_eq!(parse("0.0.0.0"), Some(0));
        assert_eq!(parse("255.255.255.255"), Some(0xFFFF_FFFF));
        for bad in [
            "0177.0.0.1",
            "01.2.3.4",
            "0x7f.0.0.1",
            "1.2.3",
            "1.2.3.4.5",
            "256.0.0.1",
            "1000.0.0.1",
            " 1.2.3.4",
            "1.2.3.4 ",
            "",
        ] {
            assert_eq!(parse(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn dotted_quad_allows_blanks_and_leading_zeros_but_no_short_forms() {
        let parse = |s: &str| parse_dotted_quad(s.as_bytes());
        assert_eq!(parse("127.0.0.1"), Some(0x7F00_0001));
        assert_eq!(parse(" 010.0.0.1\t"), Some(0x0A00_0001));
        for bad in [
            "",
            " ",
            "1.2.3",
            "1.2.3.4.5",
            "300.0.0.1",
            "1.2.3.4x",
            "localhost",
        ] {
            assert_eq!(parse(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn inet_pton6_parses_the_rfc_4291_text_form() {
        let parse = |s: &str| parse_inet_pton6(s.as_bytes());
        for good in [
            "::",
            "::1",
            "1::",
            "2001:db8::1",
            "2001:DB8:0:0:8:800:200C:417A",
            "1:2:3:4:5:6:7:8",
            "1::8",
            "::ffff:192.0.2.1",
            "64:ff9b::192.0.2.1",
        ] {
            let want: std::net::Ipv6Addr = good.parse().unwrap();
            assert_eq!(parse(good), Some(want.octets()), "{good:?}");
        }
        assert_eq!(
            parse(" ::1\t"),
            Some(std::net::Ipv6Addr::LOCALHOST.octets()),
            "blanks around the address, as AmiNetXDuo allows"
        );
        for bad in [
            "",
            ":",
            ":::",
            ":1",
            "1:",
            "1::2::3",
            "12345::",
            "1:2:3:4:5:6:7",
            "1:2:3:4:5:6:7:8:9",
            "1:2:3:4:5:6:7::8",
            "fe80::1%1",
            "::1/128",
            "::1.2.3",
            "::1.2.3.4:5",
            "::256.0.0.1",
            "g::1",
        ] {
            assert_eq!(parse(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn inet6_text_follows_rfc_5952() {
        let format = |s: &str| format_inet6(&s.parse::<std::net::Ipv6Addr>().unwrap().octets());
        assert_eq!(format("::"), "::");
        assert_eq!(format("::1"), "::1");
        assert_eq!(format("1::"), "1::");
        assert_eq!(format("2001:DB8:0:0:0:0:0:1"), "2001:db8::1");
        assert_eq!(
            format("2001:db8:0:1:1:1:1:1"),
            "2001:db8:0:1:1:1:1:1",
            "a single zero group stays"
        );
        assert_eq!(format("1:0:0:2:0:0:0:3"), "1:0:0:2::3", "the longest run");
        assert_eq!(
            format("1:0:0:2:0:0:3:4"),
            "1::2:0:0:3:4",
            "the leftmost on a tie"
        );
        assert_eq!(
            format("::ffff:192.0.2.1"),
            "::ffff:192.0.2.1",
            "IPv4-mapped"
        );
        assert_eq!(format("::192.0.2.1"), "::192.0.2.1", "IPv4-compatible");
        assert_eq!(format("::1:0:0:1"), "::1:0:0:1");
    }

    #[test]
    fn gai_strerror_has_aminetxduos_messages() {
        let text = |code: i32| gai_strerror_texts().nth(gai_strerror_index(code)).unwrap();
        assert_eq!(text(0), "no error");
        assert_eq!(text(EAI_AGAIN), "temporary failure in name resolution");
        assert_eq!(text(EAI_PROTOCOL), "resolved protocol is unknown");
        assert_eq!(text(42), "unknown error");
    }

    #[test]
    fn gai_port_is_strict_decimal_up_to_65535() {
        assert_eq!(parse_gai_port(b"80"), Some(80));
        assert_eq!(parse_gai_port(b"0"), Some(0));
        assert_eq!(parse_gai_port(b"65535"), Some(65535));
        for bad in [&b"65536"[..], b"", b"8a", b"-1", b" 80", b"0x50"] {
            assert_eq!(parse_gai_port(bad), None, "{bad:?} should not parse");
        }
    }

    #[test]
    fn addrinfo_hints_are_checked_as_aminetxduo_checks_them() {
        let hints_addr = 0x100;
        let check = |fields: [u32; 8]| {
            let mut mem = FlatMemory::new(0x1000);
            for (k, &v) in fields.iter().enumerate() {
                mem.write_u32(hints_addr + 4 * k as u32, v);
            }
            read_addrinfo_hints(&mem, hints_addr)
        };
        let hints = |flags: i32, family: i32, socktype: i32, protocol: i32| {
            let mut fields = [0; 8];
            fields[..4].copy_from_slice(&[flags, family, socktype, protocol].map(|v| v as u32));
            check(fields)
        };

        let mem = FlatMemory::new(0x1000);
        assert_eq!(read_addrinfo_hints(&mem, 0), Ok(AddrInfoHints::default()));
        assert_eq!(
            hints(AI_PASSIVE | AI_ADDRCONFIG, AF_INET, SOCK_DGRAM, IPPROTO_UDP),
            Ok(AddrInfoHints {
                flags: AI_PASSIVE | AI_ADDRCONFIG,
                family: AF_INET,
                socktype: SOCK_DGRAM,
                protocol: IPPROTO_UDP,
            })
        );
        assert_eq!(hints(0x40, 0, 0, 0), Err(EAI_BADFLAGS));
        // An IPv4-only build has no AF_INET6, spelled either way.
        assert_eq!(hints(0, AF_INET6, 0, 0), Err(EAI_FAMILY));
        assert_eq!(hints(0, AF_INET6_23, 0, 0), Err(EAI_FAMILY));
        assert_eq!(hints(0, 0, 3, 0), Err(EAI_SOCKTYPE));
        assert_eq!(hints(0, 0, 0, 1), Err(EAI_PROTOCOL));
        assert_eq!(hints(0, 0, SOCK_STREAM, IPPROTO_UDP), Err(EAI_SOCKTYPE));
        assert_eq!(hints(0, 0, SOCK_DGRAM, IPPROTO_TCP), Err(EAI_SOCKTYPE));
        assert_eq!(
            check([0, 0, 0, 0, 0, 0, 0, 0x2000]),
            Err(EAI_BADHINTS),
            "ai_next"
        );
        assert_eq!(
            check([0, 0, 0, 0, 16, 0, 0, 0]),
            Err(EAI_BADHINTS),
            "ai_addrlen"
        );
    }

    #[test]
    fn sockaddr_family_takes_both_af_inet6_spellings() {
        let family = |b0: u8, b1: u8, salen: u32| {
            let mut mem = FlatMemory::new(0x1000);
            mem.write_u8(0x100, b0);
            mem.write_u8(0x101, b1);
            sockaddr_family(&mem, 0x100, salen)
        };
        assert_eq!(family(16, AF_INET as u8, 16), Some(AF_INET));
        assert_eq!(family(0, AF_INET as u8, 16), Some(AF_INET));
        assert_eq!(family(28, 28, 28), Some(AF_INET6));
        assert_eq!(family(28, 28, 16), None, "too short for a sockaddr_in6");
        assert_eq!(family(23, 0, 28), Some(AF_INET6), "the NDK headers' layout");
        assert_eq!(
            family(0, 23, 28),
            Some(AF_INET6),
            "23 through struct sockaddr"
        );
        // Padding of 2 after a 23 is AF_INET unless the length says it's
        // a sockaddr_in6.
        assert_eq!(family(23, AF_INET as u8, 16), Some(AF_INET));
        assert_eq!(family(23, AF_INET as u8, 28), Some(AF_INET6));
        assert_eq!(family(16, 0, 16), Some(AF_UNSPEC));
        assert_eq!(family(16, AF_INET as u8, 8), None);
        assert_eq!(family(16, 99, 16), None);
    }

    /// `move.l D0,(addr).l`: keeps a result across the next call.
    fn push_store_d0(words: &mut Vec<u16>, addr: u32) {
        words.extend_from_slice(&[0x23C0, (addr >> 16) as u16, addr as u16]);
    }

    /// `movea.l (addr).l,A<n>`.
    fn push_load_a(words: &mut Vec<u16>, n: u16, addr: u32) {
        words.extend_from_slice(&[0x2079 | (n << 9), (addr >> 16) as u16, addr as u16]);
    }

    #[test]
    fn end_to_end_inet_pton_and_inet_ntop_round_trip() {
        let text_addr: u32 = 0x1_8000;
        let bin_addr: u32 = 0x1_8100;
        let out_addr: u32 = 0x1_8200;
        let pton_result: u32 = 0x1_8300;

        for (af, text) in [
            (AF_INET, "192.0.2.1"),
            (AF_INET6, "::"),
            (AF_INET6_23, "::"),
            (AF_INET6, "::1"),
            (AF_INET6_23, "::1"),
            (AF_INET6, "2001:db8::ff00:42:8329"),
            (AF_INET6_23, "::ffff:192.0.2.1"),
        ] {
            let mut words = movea_bsdsocket_base_to_a6().to_vec();
            push_move_imm_d(&mut words, 0, af as u32);
            push_move_imm_a(&mut words, 0, text_addr);
            push_move_imm_a(&mut words, 1, bin_addr);
            words.extend_from_slice(&jsr_disp16_a6(-606)); // inet_pton -> D0
            push_store_d0(&mut words, pton_result);
            push_move_imm_d(&mut words, 0, af as u32);
            push_move_imm_a(&mut words, 0, bin_addr);
            push_move_imm_a(&mut words, 1, out_addr);
            push_move_imm_d(&mut words, 1, 46); // INET6_ADDRSTRLEN
            words.extend_from_slice(&jsr_disp16_a6(-600)); // inet_ntop -> D0
            words.push(RTS);

            let (code, rt) = run_loopback_program(&words, |mem| {
                crate::guestmem::write_c_string(mem, text_addr, text.as_bytes());
            });
            let mem = rt.memory();
            assert_eq!(mem.read_u32(pton_result), 1, "inet_pton({af}, {text:?})");
            let want: Vec<u8> = if af == AF_INET {
                text.parse::<Ipv4Addr>().unwrap().octets().to_vec()
            } else {
                text.parse::<std::net::Ipv6Addr>()
                    .unwrap()
                    .octets()
                    .to_vec()
            };
            let got: Vec<u8> = (0..want.len() as u32)
                .map(|k| mem.read_u8(bin_addr + k))
                .collect();
            assert_eq!(got, want, "inet_pton({af}, {text:?})'s address");
            assert_eq!(code as u32, out_addr, "inet_ntop({af}) should return dst");
            assert_eq!(
                crate::guestmem::read_c_string(mem, out_addr),
                text.as_bytes(),
                "inet_ntop({af}) of {text:?}"
            );
        }
    }

    #[test]
    fn end_to_end_inet_ntop_fails_with_enospc_on_a_short_buffer() {
        let bin_addr: u32 = 0x1_8100;
        let out_addr: u32 = 0x1_8200;
        let ntop_result: u32 = 0x1_8300;

        // The text needs one byte more than its length, for the NUL.
        let v4 = Ipv4Addr::new(192, 0, 2, 1).octets().to_vec();
        let v6 = std::net::Ipv6Addr::LOCALHOST.octets().to_vec();
        for (af, bin, size) in [(AF_INET, &v4, 9), (AF_INET6, &v6, 3), (AF_INET6_23, &v6, 0)] {
            let mut words = movea_bsdsocket_base_to_a6().to_vec();
            push_move_imm_d(&mut words, 0, af as u32);
            push_move_imm_a(&mut words, 0, bin_addr);
            push_move_imm_a(&mut words, 1, out_addr);
            push_move_imm_d(&mut words, 1, size);
            words.extend_from_slice(&jsr_disp16_a6(-600)); // inet_ntop -> D0
            push_store_d0(&mut words, ntop_result);
            words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
            words.push(RTS);

            let (code, rt) = run_loopback_program(&words, |mem| {
                for (k, &b) in bin.iter().enumerate() {
                    mem.write_u8(bin_addr + k as u32, b);
                }
                mem.write_u8(out_addr, 0xAA);
            });
            assert_eq!(
                rt.memory().read_u32(ntop_result),
                0,
                "inet_ntop({af}, size {size})"
            );
            assert_eq!(code, ENOSPC);
            assert_eq!(
                rt.memory().read_u8(out_addr),
                0xAA,
                "dst must stay untouched"
            );
        }
    }

    #[test]
    fn end_to_end_inet_pton_rejects_malformed_text_and_unknown_families() {
        let text_addr: u32 = 0x1_8000;
        let bin_addr: u32 = 0x1_8100;
        let first: u32 = 0x1_8300;
        let second: u32 = 0x1_8304;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, AF_INET as u32);
        push_move_imm_a(&mut words, 0, text_addr);
        push_move_imm_a(&mut words, 1, bin_addr);
        words.extend_from_slice(&jsr_disp16_a6(-606)); // inet_pton -> D0 = 0
        push_store_d0(&mut words, first);
        push_move_imm_d(&mut words, 0, 99);
        push_move_imm_a(&mut words, 0, text_addr);
        push_move_imm_a(&mut words, 1, bin_addr);
        words.extend_from_slice(&jsr_disp16_a6(-606)); // inet_pton -> D0 = -1
        push_store_d0(&mut words, second);
        words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        words.push(RTS);

        // inet_aton() reads this as 127.0.0.1; inet_pton() takes no octal.
        let (code, rt) = run_loopback_program(&words, |mem| {
            crate::guestmem::write_c_string(mem, text_addr, b"0177.0.0.1");
        });
        assert_eq!(rt.memory().read_u32(first), 0, "malformed text");
        assert_eq!(rt.memory().read_u32(second) as i32, -1, "unknown family");
        assert_eq!(code, EAFNOSUPPORT);
    }

    #[test]
    fn end_to_end_inet_aton_takes_the_short_forms() {
        let text_addr: u32 = 0x1_8000;
        let in_addr: u32 = 0x1_8100;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, text_addr);
        push_move_imm_a(&mut words, 1, in_addr);
        words.extend_from_slice(&jsr_disp16_a6(-594)); // inet_aton -> D0
        words.push(RTS);

        let (code, rt) = run_loopback_program(&words, |mem| {
            crate::guestmem::write_c_string(mem, text_addr, b"0x7f.1");
        });
        assert_eq!(code, 1);
        assert_eq!(rt.memory().read_u32(in_addr), 0x7F00_0001);
    }

    const GAI_NODE_ADDR: u32 = 0x1_8000;
    const GAI_SERV_ADDR: u32 = 0x1_8100;
    const GAI_HINTS_ADDR: u32 = 0x1_8200;
    const GAI_RES_ADDR: u32 = 0x1_8300;

    /// The m68k words of `getaddrinfo(node, serv, hints, &res)`, with the
    /// strings and hints at the `GAI_*_ADDR` addresses (`NULL` for each
    /// one not wanted) and the result at `GAI_RES_ADDR`.
    fn push_getaddrinfo(words: &mut Vec<u16>, node: bool, serv: bool, hints: bool) {
        push_move_imm_a(words, 0, if node { GAI_NODE_ADDR } else { 0 });
        push_move_imm_a(words, 1, if serv { GAI_SERV_ADDR } else { 0 });
        push_move_imm_a(words, 2, if hints { GAI_HINTS_ADDR } else { 0 });
        push_move_imm_a(words, 3, GAI_RES_ADDR);
        words.extend_from_slice(&jsr_disp16_a6(-810)); // getaddrinfo -> D0
    }

    /// Runs `getaddrinfo(node, serv, hints, &res)` with a loopback-only
    /// library; `hints` are `ai_flags`, `ai_family`, `ai_socktype` and
    /// `ai_protocol`.
    fn loopback_getaddrinfo(
        node: Option<&str>,
        serv: Option<&str>,
        hints: Option<[i32; 4]>,
    ) -> (i32, Runtime<M68kCpu>) {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_getaddrinfo(&mut words, node.is_some(), serv.is_some(), hints.is_some());
        words.push(RTS);
        run_loopback_program(&words, |mem| {
            if let Some(node) = node {
                crate::guestmem::write_c_string(mem, GAI_NODE_ADDR, node.as_bytes());
            }
            if let Some(serv) = serv {
                crate::guestmem::write_c_string(mem, GAI_SERV_ADDR, serv.as_bytes());
            }
            for (k, &v) in hints.unwrap_or_default().iter().enumerate() {
                mem.write_u32(GAI_HINTS_ADDR + 4 * k as u32, v as u32);
            }
            // getaddrinfo() must clear *res also when it fails.
            mem.write_u32(GAI_RES_ADDR, 0xDEAD_BEEF);
        })
    }

    /// The fields of the `struct addrinfo` at `ai`, and its `sockaddr_in`.
    fn read_addrinfo(mem: &dyn AddressSpace, ai: u32) -> ([u32; 8], SocketAddrV4, [u8; 2]) {
        let fields = std::array::from_fn(|k| mem.read_u32(ai + 4 * k as u32));
        let sa = fields[5];
        let len_family = [mem.read_u8(sa), mem.read_u8(sa + 1)];
        (fields, read_sockaddr_in(mem, sa), len_family)
    }

    #[test]
    fn end_to_end_loopback_getaddrinfo_of_127_0_0_1_port_80() {
        let (code, mut rt) = loopback_getaddrinfo(Some("127.0.0.1"), Some("80"), None);
        assert_eq!(code, 0);
        let ai = rt.memory().read_u32(GAI_RES_ADDR);
        assert_ne!(ai, 0);
        let (fields, sa, len_family) = read_addrinfo(rt.memory(), ai);
        assert_eq!(fields[0], 0, "ai_flags");
        assert_eq!(fields[1], AF_INET as u32, "ai_family");
        assert_eq!(fields[2], SOCK_STREAM as u32, "ai_socktype");
        assert_eq!(fields[3], IPPROTO_TCP as u32, "ai_protocol");
        assert_eq!(fields[4], SOCKADDR_IN_SIZE, "ai_addrlen");
        assert_eq!(fields[6], 0, "no ai_canonname without AI_CANONNAME");
        assert_eq!(fields[7], 0, "one address: no ai_next");
        assert_eq!(len_family, [16, AF_INET as u8], "sin_len, sin_family");
        assert_eq!(sa, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80));
        assert!(
            rt.heap_mut().size_of_live_alloc(ai).is_some(),
            "the list stays until freeaddrinfo()"
        );
    }

    #[test]
    fn end_to_end_loopback_getaddrinfo_of_localhost_from_the_host_table() {
        let hints = [AI_CANONNAME, AF_INET, SOCK_DGRAM, 0];
        let (code, rt) = loopback_getaddrinfo(Some("localhost"), Some("80"), Some(hints));
        assert_eq!(code, 0);
        let mem = rt.memory();
        let (fields, sa, _) = read_addrinfo(mem, mem.read_u32(GAI_RES_ADDR));
        assert_eq!(fields[2], SOCK_DGRAM as u32, "ai_socktype");
        assert_eq!(
            fields[3], IPPROTO_UDP as u32,
            "ai_protocol from the socket type"
        );
        assert_eq!(sa, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80));
        assert_eq!(
            crate::guestmem::read_c_string(mem, fields[6]),
            b"localhost",
            "ai_canonname"
        );
    }

    #[test]
    fn end_to_end_loopback_getaddrinfo_with_no_host_is_this_machine() {
        let (code, rt) = loopback_getaddrinfo(None, Some("8080"), None);
        assert_eq!(code, 0);
        let mem = rt.memory();
        let (_, sa, _) = read_addrinfo(mem, mem.read_u32(GAI_RES_ADDR));
        assert_eq!(sa, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));

        let hints = [AI_PASSIVE, 0, 0, 0];
        let (code, rt) = loopback_getaddrinfo(None, Some("8080"), Some(hints));
        assert_eq!(code, 0);
        let mem = rt.memory();
        let (_, sa, _) = read_addrinfo(mem, mem.read_u32(GAI_RES_ADDR));
        assert_eq!(sa, SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 8080));
    }

    #[test]
    fn end_to_end_loopback_getaddrinfo_asks_no_name_server() {
        // A name the host resolves, but a stack with no name server can't.
        let (code, rt) = loopback_getaddrinfo(Some("example.com"), Some("80"), None);
        assert_eq!(code, EAI_AGAIN);
        assert_eq!(rt.memory().read_u32(GAI_RES_ADDR), 0, "*res must be NULL");

        let hints = [AI_NUMERICHOST, 0, 0, 0];
        let (code, _) = loopback_getaddrinfo(Some("localhost"), None, Some(hints));
        assert_eq!(code, EAI_NONAME, "AI_NUMERICHOST takes no names");

        // Only the loopback interface: AI_ADDRCONFIG finds no IPv4 address.
        let hints = [AI_ADDRCONFIG, 0, 0, 0];
        let (code, _) = loopback_getaddrinfo(Some("127.0.0.1"), None, Some(hints));
        assert_eq!(code, EAI_ADDRFAMILY);
    }

    #[test]
    fn end_to_end_getaddrinfo_rejects_what_aminetxduo_rejects() {
        let (code, _) = loopback_getaddrinfo(None, None, None);
        assert_eq!(code, EAI_NONAME, "neither host nor service");
        let (code, _) = loopback_getaddrinfo(Some("127.0.0.1"), None, Some([0, AF_INET6, 0, 0]));
        assert_eq!(code, EAI_FAMILY, "an IPv4-only build has no AF_INET6");
        let hints = [AI_NUMERICSERV, 0, 0, 0];
        let (code, _) = loopback_getaddrinfo(Some("127.0.0.1"), Some("http"), Some(hints));
        assert_eq!(code, EAI_NONAME, "AI_NUMERICSERV takes no names");
        let (code, _) = loopback_getaddrinfo(Some("127.0.0.1"), Some("no-such-service"), None);
        assert_eq!(code, EAI_SERVICE);
    }

    #[test]
    fn end_to_end_freeaddrinfo_frees_the_list_and_ignores_stray_pointers() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_getaddrinfo(&mut words, true, true, false);
        push_load_a(&mut words, 0, GAI_RES_ADDR);
        words.extend_from_slice(&jsr_disp16_a6(-804)); // freeaddrinfo(res)
        push_load_a(&mut words, 0, GAI_RES_ADDR);
        words.extend_from_slice(&jsr_disp16_a6(-804)); // freeaddrinfo(res) again
        push_move_imm_a(&mut words, 0, GAI_NODE_ADDR);
        words.extend_from_slice(&jsr_disp16_a6(-804)); // a stray pointer
        push_move_imm_a(&mut words, 0, 0);
        words.extend_from_slice(&jsr_disp16_a6(-804)); // NULL
        words.push(RTS);

        let (_, mut rt) = run_loopback_program(&words, |mem| {
            crate::guestmem::write_c_string(mem, GAI_NODE_ADDR, b"127.0.0.1");
            crate::guestmem::write_c_string(mem, GAI_SERV_ADDR, b"80");
        });
        let ai = rt.memory().read_u32(GAI_RES_ADDR);
        assert_ne!(ai, 0, "getaddrinfo should succeed");
        assert_eq!(
            rt.heap_mut().size_of_live_alloc(ai),
            None,
            "the node is freed"
        );
        assert_eq!(
            crate::guestmem::read_c_string(rt.memory(), GAI_NODE_ADDR),
            b"127.0.0.1",
            "a stray pointer must not be touched"
        );
    }

    #[test]
    fn end_to_end_gai_strerror_keeps_its_messages() {
        let first: u32 = 0x1_8300;
        let unknown: u32 = 0x1_8304;

        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, EAI_AGAIN as u32);
        words.extend_from_slice(&jsr_disp16_a6(-816)); // gai_strerror -> D0
        push_store_d0(&mut words, first);
        push_move_imm_a(&mut words, 0, 1234);
        words.extend_from_slice(&jsr_disp16_a6(-816));
        push_store_d0(&mut words, unknown);
        // The code goes in A0: D0 must not matter.
        push_move_imm_d(&mut words, 0, EAI_FAMILY as u32);
        push_move_imm_a(&mut words, 0, EAI_AGAIN as u32);
        words.extend_from_slice(&jsr_disp16_a6(-816));
        words.push(RTS);

        let (code, rt) = run_loopback_program(&words, |_| {});
        let mem = rt.memory();
        let first = mem.read_u32(first);
        assert_eq!(
            crate::guestmem::read_c_string(mem, first),
            b"temporary failure in name resolution"
        );
        assert_eq!(
            crate::guestmem::read_c_string(mem, mem.read_u32(unknown)),
            b"unknown error"
        );
        assert_eq!(code as u32, first, "the same string again, not a new copy");
    }

    const GNI_SA_ADDR: u32 = 0x1_8000;
    const GNI_HOST_ADDR: u32 = 0x1_8100;
    const GNI_SERV_ADDR: u32 = 0x1_8200;

    /// Runs `getnameinfo()` on the socket address `sa` with a
    /// loopback-only library, a `hostlen`-byte host buffer and a 32-byte
    /// service buffer: its result, and the host and service text.
    fn loopback_getnameinfo(sa: &[u8], flags: u32, hostlen: u32) -> (i32, Vec<u8>, Vec<u8>) {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, GNI_SA_ADDR);
        push_move_imm_d(&mut words, 0, sa.len() as u32);
        push_move_imm_a(&mut words, 1, GNI_HOST_ADDR);
        push_move_imm_d(&mut words, 1, hostlen);
        push_move_imm_a(&mut words, 2, GNI_SERV_ADDR);
        push_move_imm_d(&mut words, 2, 32);
        push_move_imm_d(&mut words, 3, flags);
        words.extend_from_slice(&jsr_disp16_a6(-822)); // getnameinfo -> D0
        words.push(RTS);

        let (code, rt) = run_loopback_program(&words, |mem| {
            for (k, &b) in sa.iter().enumerate() {
                mem.write_u8(GNI_SA_ADDR + k as u32, b);
            }
        });
        let mem = rt.memory();
        (
            code,
            crate::guestmem::read_c_string(mem, GNI_HOST_ADDR),
            crate::guestmem::read_c_string(mem, GNI_SERV_ADDR),
        )
    }

    fn sockaddr_in_bytes(sa: SocketAddrV4) -> Vec<u8> {
        let mut mem = FlatMemory::new(0x100);
        write_sockaddr_in(&mut mem, 0, sa);
        (0..SOCKADDR_IN_SIZE).map(|k| mem.read_u8(k)).collect()
    }

    /// A 28-byte `sockaddr_in6`: `b0` and `b1` are `sin6_len` and
    /// `sin6_family`, or the NDK headers' family and padding.
    fn sockaddr_in6_bytes(b0: u8, b1: u8, port: u16, addr: &str) -> Vec<u8> {
        let mut bytes = vec![b0, b1];
        bytes.extend_from_slice(&port.to_be_bytes());
        bytes.extend_from_slice(&[0; 4]); // sin6_flowinfo
        bytes.extend_from_slice(&addr.parse::<std::net::Ipv6Addr>().unwrap().octets());
        bytes.extend_from_slice(&[0; 4]); // sin6_scope_id
        bytes
    }

    #[test]
    fn end_to_end_loopback_getnameinfo_of_127_0_0_1_port_80() {
        let sa = sockaddr_in_bytes(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80));
        assert_eq!(
            loopback_getnameinfo(&sa, NI_NUMERICSERV, 64),
            (0, b"localhost".to_vec(), b"80".to_vec()),
            "the loopback host table names 127.0.0.1"
        );
        assert_eq!(
            loopback_getnameinfo(&sa, NI_NUMERICHOST | NI_NUMERICSERV, 64),
            (0, b"127.0.0.1".to_vec(), b"80".to_vec())
        );
        // The services database is the host's, as getservbyport()'s.
        let (code, host, serv) = loopback_getnameinfo(&sa, NI_NUMERICHOST, 64);
        assert_eq!((code, host), (0, b"127.0.0.1".to_vec()));
        assert_eq!(serv, b"http", "port 80/tcp in the host's services database");
    }

    #[test]
    fn end_to_end_loopback_getnameinfo_asks_no_name_server() {
        // TEST-NET-1 (RFC 5737): never a real host.
        let sa = sockaddr_in_bytes(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 7));
        assert_eq!(
            loopback_getnameinfo(&sa, NI_NUMERICSERV, 64),
            (0, b"192.0.2.1".to_vec(), b"7".to_vec()),
            "no name: the numeric host"
        );
        assert_eq!(loopback_getnameinfo(&sa, NI_NAMEREQD, 64).0, EAI_AGAIN);
        let link_local = sockaddr_in_bytes(SocketAddrV4::new(Ipv4Addr::new(169, 254, 1, 1), 7));
        assert_eq!(
            loopback_getnameinfo(&link_local, NI_NAMEREQD, 64).0,
            EAI_NONAME
        );
    }

    #[test]
    fn end_to_end_getnameinfo_of_ipv6_addresses_is_numeric() {
        let flags = NI_NUMERICSERV;
        let loopback6 = sockaddr_in6_bytes(28, AF_INET6 as u8, 80, "::1");
        assert_eq!(
            loopback_getnameinfo(&loopback6, flags, 64),
            (0, b"::1".to_vec(), b"80".to_vec())
        );
        let ndk_layout = sockaddr_in6_bytes(AF_INET6_23 as u8, 0, 80, "2001:db8::1");
        assert_eq!(
            loopback_getnameinfo(&ndk_layout, flags, 64),
            (0, b"2001:db8::1".to_vec(), b"80".to_vec())
        );
        // The IPv4 address an IPv4-mapped one embeds is looked up.
        let mapped = sockaddr_in6_bytes(28, AF_INET6 as u8, 80, "::ffff:127.0.0.1");
        assert_eq!(loopback_getnameinfo(&mapped, flags, 64).1, b"localhost");
        assert_eq!(
            loopback_getnameinfo(&loopback6, NI_NAMEREQD, 64).0,
            EAI_NONAME
        );
        let any6 = sockaddr_in6_bytes(28, AF_INET6 as u8, 80, "::");
        assert_eq!(loopback_getnameinfo(&any6, flags, 64).0, EAI_NONAME);
    }

    #[test]
    fn end_to_end_getnameinfo_rejects_what_aminetxduo_rejects() {
        let sa = sockaddr_in_bytes(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80));
        assert_eq!(
            loopback_getnameinfo(&sa, NI_NUMERICHOST, 9).0,
            EAI_MEMORY,
            "\"127.0.0.1\" and its NUL need 10 bytes"
        );
        assert_eq!(
            loopback_getnameinfo(&sa, NI_NUMERICHOST, 10).1,
            b"127.0.0.1"
        );
        assert_eq!(loopback_getnameinfo(&sa, 0x100, 64).0, EAI_BADFLAGS);
        assert_eq!(loopback_getnameinfo(&sa[..8], 0, 64).0, EAI_FAMILY);
        let mut unknown = sa.clone();
        unknown[1] = 99;
        assert_eq!(loopback_getnameinfo(&unknown, 0, 64).0, EAI_FAMILY);
    }

    // --- gethostbyname_r() and gethostbyaddr_r() ---

    const R_NAME: u32 = 0x1_8000;
    const R_HP: u32 = 0x1_8100;
    const R_BUF: u32 = 0x1_8200;
    const R_HE: u32 = 0x1_8300;
    /// What the caller's `*he` holds before a call, to tell "not written".
    const HE_UNTOUCHED: u32 = 0x5A5A_5A5A;

    /// One reentrant lookup in loopback mode: `data` and `addr` are the
    /// register values `(number, value)`, and the guest ends with `D0` the
    /// call's result, or `Errno()` after it if `then_errno`.
    fn run_r_lookup(
        lvo: i32,
        data: &[(u16, u32)],
        addr: &[(u16, u32)],
        then_errno: bool,
        setup: impl FnOnce(&mut FlatMemory),
    ) -> (u32, Runtime<M68kCpu>) {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        for &(n, v) in data {
            push_move_imm_d(&mut words, n, v);
        }
        for &(n, v) in addr {
            push_move_imm_a(&mut words, n, v);
        }
        words.extend_from_slice(&jsr_disp16_a6(lvo));
        if then_errno {
            words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno() -> D0
        }
        words.push(RTS);
        let (code, rt) = run_loopback_program(&words, |mem| {
            mem.write_u32(R_HE, HE_UNTOUCHED);
            setup(mem);
        });
        (code as u32, rt)
    }

    /// `gethostbyname_r(name, R_HP, buf, buflen, he)`.
    fn gethostbyname_r(
        name: &str,
        buf: u32,
        buflen: u32,
        he: u32,
        then_errno: bool,
    ) -> (u32, Runtime<M68kCpu>) {
        run_r_lookup(
            -738,
            &[(0, buflen)],
            &[(0, R_NAME), (1, R_HP), (2, buf), (3, he)],
            then_errno,
            |mem| {
                crate::guestmem::write_c_string(mem, R_NAME, name.as_bytes());
            },
        )
    }

    /// The `struct hostent` at `hp`: its name, aliases, and addresses.
    fn read_hostent(
        mem: &dyn AddressSpace,
        hp: u32,
    ) -> (String, Vec<u32>, u32, u32, Vec<Ipv4Addr>) {
        let name = crate::guestmem::read_c_string(mem, mem.read_u32(hp));
        let mut aliases = Vec::new();
        let mut at = mem.read_u32(hp + 4);
        while mem.read_u32(at) != 0 {
            aliases.push(mem.read_u32(at));
            at += 4;
        }
        let mut addrs = Vec::new();
        let mut at = mem.read_u32(hp + 16);
        while mem.read_u32(at) != 0 {
            addrs.push(Ipv4Addr::from(mem.read_u32(mem.read_u32(at))));
            at += 4;
        }
        (
            String::from_utf8(name).unwrap(),
            aliases,
            mem.read_u32(hp + 8),
            mem.read_u32(hp + 12),
            addrs,
        )
    }

    #[test]
    fn end_to_end_gethostbyname_r_fills_the_callers_buffer() {
        let (hp, rt) = gethostbyname_r("localhost", R_BUF, 64, R_HE, false);
        let mem = rt.memory();
        assert_eq!(hp, R_HP, "D0 is the caller's hostent");
        let (name, aliases, addrtype, length, addrs) = read_hostent(mem, hp);
        assert_eq!(name, "localhost");
        assert!(aliases.is_empty());
        assert_eq!((addrtype, length), (AF_INET as u32, 4));
        assert_eq!(addrs, [Ipv4Addr::LOCALHOST]);
        assert_eq!(mem.read_u32(R_HE), 0, "*he is NETDB_SUCCESS");
        // AmiNetXDuo's layout: the address list (a pointer and a NULL), the
        // alias list (a NULL), the address, then the name.
        assert_eq!(mem.read_u32(hp + 16), R_BUF);
        assert_eq!(mem.read_u32(hp + 4), R_BUF + 8);
        assert_eq!(mem.read_u32(R_BUF), R_BUF + 12);
        assert_eq!(mem.read_u32(hp), R_BUF + 16);
    }

    #[test]
    fn end_to_end_gethostbyname_r_aligns_an_odd_buffer_and_counts_the_slack() {
        // 17 bytes are the lists, the address and "localhost" and its NUL
        // (16 + 10), plus the 3 bytes of slack that step R_BUF + 1 up to a
        // longword: 29. One byte fewer is too small.
        let odd = R_BUF + 1;
        let (hp, rt) = gethostbyname_r("localhost", odd, 29, R_HE, false);
        assert_eq!(hp, R_HP, "exactly enough");
        assert_eq!(rt.memory().read_u32(hp + 16), R_BUF + 4, "aligned up");
        let (name, _, _, _, addrs) = read_hostent(rt.memory(), hp);
        assert_eq!(
            (name.as_str(), addrs),
            ("localhost", vec![Ipv4Addr::LOCALHOST])
        );

        let (short, rt) = gethostbyname_r("localhost", odd, 28, R_HE, false);
        assert_eq!(short, 0);
        assert_eq!(rt.memory().read_u32(R_HE) as i32, NETDB_INTERNAL);
        let (errno, _) = gethostbyname_r("localhost", odd, 28, R_HE, true);
        assert_eq!(errno as i32, ERANGE);
    }

    #[test]
    fn end_to_end_gethostbyname_r_with_no_hostent_or_buffer_is_efault() {
        for (hp_given, buf) in [(false, R_BUF), (true, 0)] {
            let (code, rt) = run_r_lookup(
                -738,
                &[(0, 64)],
                &[
                    (0, R_NAME),
                    (1, if hp_given { R_HP } else { 0 }),
                    (2, buf),
                    (3, R_HE),
                ],
                false,
                |mem| {
                    crate::guestmem::write_c_string(mem, R_NAME, b"localhost");
                },
            );
            assert_eq!(code, 0);
            assert_eq!(rt.memory().read_u32(R_HE) as i32, NETDB_INTERNAL);
        }
        let (errno, _) = run_r_lookup(
            -738,
            &[(0, 64)],
            &[(0, R_NAME), (1, 0), (2, R_BUF), (3, R_HE)],
            true,
            |mem| {
                crate::guestmem::write_c_string(mem, R_NAME, b"localhost");
            },
        );
        assert_eq!(errno as i32, EFAULT);
    }

    #[test]
    fn end_to_end_gethostbyname_r_with_pointers_at_the_top_of_memory_does_not_overflow() {
        // The pointers are the program's: a buffer and a hostent that run
        // past 0xFFFFFFFF wrap, as other handlers' writes do, rather than
        // panicking the host in a debug build.
        let (code, _) = run_r_lookup(
            -738,
            &[(0, 64)],
            &[(0, R_NAME), (1, 0xFFFF_FFF8), (2, 0xFFFF_FFF1), (3, R_HE)],
            false,
            |mem| {
                crate::guestmem::write_c_string(mem, R_NAME, b"localhost");
            },
        );
        assert_eq!(
            code, 0xFFFF_FFF8,
            "D0 is the caller's hostent, wherever it is"
        );
    }

    #[test]
    fn end_to_end_gethostbyname_r_takes_a_null_he() {
        let (hp, rt) = gethostbyname_r("localhost", R_BUF, 64, 0, false);
        assert_eq!(hp, R_HP);
        assert_eq!(rt.memory().read_u32(R_HE), HE_UNTOUCHED);
        let (failed, _) = gethostbyname_r("example.com", R_BUF, 64, 0, false);
        assert_eq!(failed, 0);
    }

    #[test]
    fn end_to_end_gethostbyname_r_reports_a_failed_lookup_in_he() {
        // No name server: another name is TRY_AGAIN; no name at all is
        // HOST_NOT_FOUND.
        for (name, code) in [("example.com", TRY_AGAIN), ("", HOST_NOT_FOUND)] {
            let (hp, rt) = gethostbyname_r(name, R_BUF, 64, R_HE, false);
            assert_eq!(hp, 0, "{name:?}");
            assert_eq!(rt.memory().read_u32(R_HE) as i32, code, "{name:?}");
        }
    }

    #[test]
    fn end_to_end_gethostbyname_r_names_an_alias_and_a_numeric_address() {
        let (hp, rt) = gethostbyname_r("loopback", R_BUF, 64, R_HE, false);
        let (name, _, _, _, addrs) = read_hostent(rt.memory(), hp);
        assert_eq!(
            (name.as_str(), addrs),
            ("localhost", vec![Ipv4Addr::LOCALHOST])
        );

        // A 4.3BSD numeric address is its own name and address.
        let (hp, rt) = gethostbyname_r("0x7f.1", R_BUF, 64, R_HE, false);
        let (name, _, _, _, addrs) = read_hostent(rt.memory(), hp);
        assert_eq!(
            (name.as_str(), addrs),
            ("0x7f.1", vec![Ipv4Addr::LOCALHOST])
        );
    }

    /// `gethostbyaddr_r(&127.0.0.1-ish, len, type, R_HP, R_BUF, 64, he)`.
    fn gethostbyaddr_r(
        addr: Ipv4Addr,
        len: u32,
        type_: u32,
        then_errno: bool,
    ) -> (u32, Runtime<M68kCpu>) {
        run_r_lookup(
            -744,
            &[(0, len), (1, type_), (2, 64)],
            &[(0, R_NAME), (1, R_HP), (2, R_BUF), (3, R_HE)],
            then_errno,
            |mem| mem.write_u32(R_NAME, u32::from(addr)),
        )
    }

    #[test]
    fn end_to_end_gethostbyaddr_r_names_127_0_0_1_and_no_other_address() {
        let (hp, rt) = gethostbyaddr_r(Ipv4Addr::LOCALHOST, 4, AF_INET as u32, false);
        assert_eq!(hp, R_HP);
        let (name, aliases, _, _, addrs) = read_hostent(rt.memory(), hp);
        assert_eq!(name, "localhost");
        assert!(aliases.is_empty());
        assert_eq!(addrs, [Ipv4Addr::LOCALHOST]);
        assert_eq!(rt.memory().read_u32(R_HE), 0);

        let (hp, rt) = gethostbyaddr_r(Ipv4Addr::new(192, 0, 2, 1), 4, AF_INET as u32, false);
        assert_eq!(hp, 0);
        assert_eq!(
            rt.memory().read_u32(R_HE) as i32,
            TRY_AGAIN,
            "no name server"
        );
    }

    #[test]
    fn end_to_end_gethostbyaddr_r_wants_a_four_byte_inet_address() {
        // As in AmiNetXDuo: NO_RECOVERY in *he, EAFNOSUPPORT in Errno().
        for (len, type_) in [(4, 3), (5, AF_INET as u32), (0, AF_INET as u32)] {
            let (hp, rt) = gethostbyaddr_r(Ipv4Addr::LOCALHOST, len, type_, false);
            assert_eq!(hp, 0, "len {len} type {type_}");
            assert_eq!(rt.memory().read_u32(R_HE) as i32, NO_RECOVERY);
            let (errno, _) = gethostbyaddr_r(Ipv4Addr::LOCALHOST, len, type_, true);
            assert_eq!(errno as i32, EAFNOSUPPORT);
        }
    }

    #[test]
    fn lookup_host_by_name_reads_numeric_forms_before_asking_a_name_server() {
        let loopback = |name: &str| lookup_host_by_name(NetAccess::Loopback, name.as_bytes());
        // A numeric address is its own name, in any 4.3BSD form (the strict
        // parser the lookup used before read none of the last two).
        for text in ["127.0.0.1", "10.1.2.3", "127.1", "0x7f.1"] {
            let (name, addrs) = loopback(text).unwrap();
            assert_eq!(name, text.as_bytes(), "{text}");
            assert_eq!(addrs.len(), 1, "{text}");
        }
        assert_eq!(loopback("127.1").unwrap().1, [Ipv4Addr::LOCALHOST]);
        assert_eq!(loopback("LocalHost").unwrap().0, b"localhost");
        assert_eq!(loopback("example.com"), Err(TRY_AGAIN));
        assert_eq!(loopback(""), Err(HOST_NOT_FOUND));
    }

    #[test]
    fn lookup_host_by_name_reads_a_numeric_address_with_the_host_network_too() {
        // The numeric forms are read before any resolver is asked, so this
        // needs no network: "1" is the address 0.0.0.1, named as it was given.
        let host = |name: &str| lookup_host_by_name(NetAccess::Host, name.as_bytes());
        assert_eq!(
            host("127.1").unwrap(),
            (b"127.1".to_vec(), vec![Ipv4Addr::LOCALHOST])
        );
        assert_eq!(
            host("1").unwrap(),
            (b"1".to_vec(), vec![Ipv4Addr::new(0, 0, 0, 1)])
        );
        assert_eq!(host("0x7f.0.0.1").unwrap().1, [Ipv4Addr::LOCALHOST]);
        assert_eq!(host(""), Err(HOST_NOT_FOUND));
    }

    #[test]
    fn lookup_host_by_addr_in_loopback_knows_only_localhost() {
        let loopback = |addr| lookup_host_by_addr(NetAccess::Loopback, addr);
        assert_eq!(loopback(Ipv4Addr::LOCALHOST).unwrap(), b"localhost");
        assert_eq!(loopback(Ipv4Addr::new(127, 0, 0, 2)), Err(TRY_AGAIN));
        assert_eq!(loopback(Ipv4Addr::new(8, 8, 8, 8)), Err(TRY_AGAIN));
    }

    // --- the local database iterators and the SBTC_HAVE_* tags ---

    /// A loopback program whose runtime has `setup` applied to its
    /// bsdsocket state first; the guest's `D0` at its end, and the runtime.
    fn run_with_state(
        words: &[u16],
        setup_state: impl FnOnce(&mut BsdSocketState),
        setup_mem: impl FnOnce(&mut FlatMemory),
    ) -> (i32, Runtime<M68kCpu>) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        setup_mem(&mut mem);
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
        rt.enable_bsdsocket(NetAccess::Loopback);
        setup_state(rt.bsdsocket_state_mut());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        (code, rt)
    }

    fn service(name: &str, aliases: &[&str], port: u16, proto: &str) -> crate::netdb::ServiceEntry {
        crate::netdb::ServiceEntry {
            name: name.into(),
            aliases: aliases.iter().map(|a| (*a).into()).collect(),
            port,
            proto: proto.into(),
        }
    }

    /// The `struct servent` at `at`: name, aliases, port, protocol.
    fn read_servent(mem: &dyn AddressSpace, at: u32) -> (String, Vec<String>, u32, String) {
        let string = |p: u32| String::from_utf8(crate::guestmem::read_c_string(mem, p)).unwrap();
        let mut aliases = Vec::new();
        let mut list = mem.read_u32(at + 4);
        while mem.read_u32(list) != 0 {
            aliases.push(string(mem.read_u32(list)));
            list += 4;
        }
        (
            string(mem.read_u32(at)),
            aliases,
            mem.read_u32(at + 8),
            string(mem.read_u32(at + 12)),
        )
    }

    /// Calls the vectors in `lvos` in order (each with `D0` = 1, `setXent`'s
    /// argument), leaving the last's `D0` as the program's result.
    fn call_vectors(lvos: &[i32]) -> Vec<u16> {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        for &lvo in lvos {
            push_move_imm_d(&mut words, 0, 1);
            words.extend_from_slice(&jsr_disp16_a6(lvo));
        }
        words.push(RTS);
        words
    }

    fn sample_services() -> Vec<crate::netdb::ServiceEntry> {
        vec![
            service("echo", &[], 7, "tcp"),
            service("http", &["www", "www-http"], 80, "tcp"),
            service("domain", &[], 53, "udp"),
        ]
    }

    #[test]
    fn end_to_end_getservent_steps_through_the_database_and_ends_with_null() {
        // getservent x3 then x1 more: the fourth is past the end.
        for (calls, expected) in [
            (1, Some(("echo", vec![], 7, "tcp"))),
            (2, Some(("http", vec!["www", "www-http"], 80, "tcp"))),
            (3, Some(("domain", vec![], 53, "udp"))),
            (4, None),
        ] {
            let (ptr, rt) = run_with_state(
                &call_vectors(&vec![-588; calls]),
                |state| state.services = Some(sample_services()),
                |_| {},
            );
            match expected {
                Some((name, aliases, port, proto)) => {
                    let got = read_servent(rt.memory(), ptr as u32);
                    let aliases: Vec<String> = aliases.into_iter().map(String::from).collect();
                    assert_eq!(
                        got,
                        (name.into(), aliases, port, proto.into()),
                        "call {calls}"
                    );
                }
                None => assert_eq!(ptr, 0, "the end of the database is NULL"),
            }
        }
    }

    #[test]
    fn end_to_end_setservent_rewinds_and_endservent_closes_the_database() {
        // get, get, setservent: the next is the first again.
        let mut words = call_vectors(&[-588, -588, -576, -588]);
        let (ptr, mut rt) = run_with_state(
            &words,
            |state| state.services = Some(sample_services()),
            |_| {},
        );
        assert_eq!(read_servent(rt.memory(), ptr as u32).0, "echo");
        assert_eq!(rt.bsdsocket_state_mut().service_cursor, 1);

        // endservent drops the database (it is read again on the next call)
        // and the position with it.
        words = call_vectors(&[-588, -582]);
        let (_, mut rt) = run_with_state(
            &words,
            |state| state.services = Some(sample_services()),
            |_| {},
        );
        let state = rt.bsdsocket_state_mut();
        assert_eq!(state.service_cursor, 0);
        assert!(state.services.is_none());
    }

    #[test]
    fn end_to_end_getprotoent_steps_through_the_protocols() {
        let protocols = || {
            vec![
                crate::netdb::ProtocolEntry {
                    name: "ip".into(),
                    aliases: vec!["IP".into()],
                    number: 0,
                },
                crate::netdb::ProtocolEntry {
                    name: "tcp".into(),
                    aliases: vec![],
                    number: 6,
                },
            ]
        };
        for (calls, name, aliases, number) in [(1, "ip", vec!["IP"], 0), (2, "tcp", vec![], 6)] {
            let (ptr, rt) = run_with_state(
                &call_vectors(&vec![-570; calls]),
                |state| state.protocols = Some(protocols()),
                |_| {},
            );
            let mem = rt.memory();
            let at = ptr as u32;
            let got_name =
                String::from_utf8(crate::guestmem::read_c_string(mem, mem.read_u32(at))).unwrap();
            let mut got_aliases = Vec::new();
            let mut list = mem.read_u32(at + 4);
            while mem.read_u32(list) != 0 {
                got_aliases.push(
                    String::from_utf8(crate::guestmem::read_c_string(mem, mem.read_u32(list)))
                        .unwrap(),
                );
                list += 4;
            }
            assert_eq!(
                (got_name.as_str(), got_aliases, mem.read_u32(at + 8)),
                (
                    name,
                    aliases.iter().map(|a| a.to_string()).collect(),
                    number
                ),
                "call {calls}"
            );
        }
        let (ptr, _) = run_with_state(
            &call_vectors(&[-570, -570, -570]),
            |state| state.protocols = Some(protocols()),
            |_| {},
        );
        assert_eq!(ptr, 0, "past the end");
        // setprotoent rewinds.
        let (ptr, rt) = run_with_state(
            &call_vectors(&[-570, -570, -558, -570]),
            |state| state.protocols = Some(protocols()),
            |_| {},
        );
        assert_eq!(
            rt.memory().read_u32(rt.memory().read_u32(ptr as u32)),
            u32::from_be_bytes(*b"ip\0\0")
        );
    }

    #[test]
    fn end_to_end_the_network_database_is_empty() {
        let (ptr, _) = run_with_state(&call_vectors(&[-540, -552, -546, -552]), |_| {}, |_| {});
        assert_eq!(ptr, 0);
    }

    const TAG_GETVAL: fn(u32) -> u32 = |code| TAG_USER | (code << 1);

    /// `SocketBaseTagList(tags)` over `(tag, ti_Data)` pairs written at
    /// `0x1_8000`; returns the runtime to read the pairs back.
    fn socket_base_tags(pairs: &[(u32, u32)]) -> Runtime<M68kCpu> {
        let tags: u32 = 0x1_8000;
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, tags);
        words.extend_from_slice(&jsr_disp16_a6(-294));
        words.push(RTS);
        let (_, rt) = run_with_state(
            &words,
            |_| {},
            |mem| {
                for (i, &(tag, data)) in pairs.iter().enumerate() {
                    mem.write_u32(tags + i as u32 * 8, tag);
                    mem.write_u32(tags + i as u32 * 8 + 4, data);
                }
                mem.write_u32(tags + pairs.len() as u32 * 8, TAG_DONE);
            },
        );
        rt
    }

    #[test]
    fn end_to_end_the_have_tags_say_which_apis_are_there() {
        // By value, the answer replaces ti_Data. Local database and
        // gethostbyname_r are there; the interface and DNS APIs are not.
        let by_value = [
            (59, 1),
            (69, 1),
            (60, 1),
            (47, 1),
            (54, 0),
            (67, 0),
            (41, 0),
        ];
        let pairs: Vec<(u32, u32)> = by_value
            .iter()
            .map(|&(code, _)| (TAG_GETVAL(code), 0xDEAD))
            .collect();
        let rt = socket_base_tags(&pairs);
        for (i, &(code, expected)) in by_value.iter().enumerate() {
            assert_eq!(
                rt.memory().read_u32(0x1_8004 + i as u32 * 8),
                expected,
                "SBTC code {code}"
            );
        }
        // By reference, through the pointer in ti_Data; a NULL one is ignored.
        let slot: u32 = 0x1_9000;
        let rt = socket_base_tags(&[
            (TAG_GETVAL(69) | SBTF_REF, slot),
            (TAG_GETVAL(59) | SBTF_REF, 0),
        ]);
        assert_eq!(rt.memory().read_u32(slot), 1);
    }

    #[test]
    fn end_to_end_the_errno_tags_can_be_read_by_value() {
        // SBTM_GETVAL of the errno and h_errno pointers: the address of the
        // library's own storage, which then follows the library's errno.
        let rt = socket_base_tags(&[
            (TAG_GETVAL(SBTC_ERRNOLONGPTR), 0xDEAD),
            (TAG_GETVAL(SBTC_HERRNOLONGPTR), 0xDEAD),
        ]);
        for i in 0..2 {
            let ptr = rt.memory().read_u32(0x1_8004 + i * 8);
            assert_ne!(ptr, 0xDEAD, "tag {i} was answered");
            assert_ne!(ptr, 0, "tag {i} is the address of storage");
        }
    }

    #[test]
    fn end_to_end_socket_base_tags_can_be_read_by_value_as_well_as_by_reference() {
        // SBTM_SETVAL(SBTC_BREAKMASK) then SBTM_GETVAL / GETREF of it.
        let slot: u32 = 0x1_9000;
        let rt = socket_base_tags(&[
            (TAG_GETVAL(SBTC_BREAKMASK) | SBTF_SET, 0x1234),
            (TAG_GETVAL(SBTC_BREAKMASK), 0xDEAD),
            (TAG_GETVAL(SBTC_BREAKMASK) | SBTF_REF, slot),
            (TAG_GETVAL(SBTC_DTABLESIZE), 0xDEAD),
        ]);
        assert_eq!(rt.memory().read_u32(0x1_8000 + 8 + 4), 0x1234, "by value");
        assert_eq!(rt.memory().read_u32(slot), 0x1234, "by reference");
        assert_eq!(
            rt.memory().read_u32(0x1_8000 + 24 + 4),
            MAX_OPEN_SOCKETS as u32
        );
    }

    // --- In_LocalAddr() and In_CanForward() ---

    /// `In_LocalAddr` (`-612`) or `In_CanForward` (`-618`) of `address`, in a
    /// guest with the given access: its `D0`.
    fn address_helper(lvo: i32, address: Ipv4Addr, access: NetAccess) -> u32 {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_d(&mut words, 0, u32::from(address));
        words.extend_from_slice(&jsr_disp16_a6(lvo));
        words.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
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
        rt.enable_bsdsocket(access);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed") as u32
    }

    #[test]
    fn end_to_end_in_localaddr_with_only_the_loopback_interface() {
        for (address, expected) in [
            (Ipv4Addr::LOCALHOST, 1),
            (Ipv4Addr::new(127, 200, 3, 4), 1),
            (Ipv4Addr::new(192, 168, 1, 5), 0),
            (Ipv4Addr::new(8, 8, 8, 8), 0),
        ] {
            assert_eq!(
                address_helper(-612, address, NetAccess::Loopback),
                expected,
                "In_LocalAddr({address})"
            );
        }
    }

    #[test]
    fn end_to_end_in_localaddr_with_the_host_network_knows_the_hosts_interfaces() {
        // Loopback is local on any host; and so is each address the host's
        // own interfaces have.
        assert_eq!(
            address_helper(-612, Ipv4Addr::LOCALHOST, NetAccess::Host),
            1
        );
        // (An interface with a zero mask, some tunnels have one, is attached
        // to no network.)
        let networks = crate::netif::host_ipv4_networks();
        if let Some(own) = networks.iter().find(|n| !n.netmask.is_unspecified()) {
            assert_eq!(
                address_helper(-612, own.address, NetAccess::Host),
                1,
                "{own:?}"
            );
        }
    }

    #[test]
    fn end_to_end_in_canforward_is_the_same_in_every_mode() {
        for access in [NetAccess::Host, NetAccess::Loopback] {
            for (address, expected) in [
                (Ipv4Addr::new(8, 8, 8, 8), 1),
                (Ipv4Addr::new(10, 1, 2, 3), 1),
                (Ipv4Addr::LOCALHOST, 0),
                (Ipv4Addr::new(0, 1, 2, 3), 0),
                (Ipv4Addr::new(224, 0, 0, 1), 0),
                (Ipv4Addr::new(255, 255, 255, 255), 0),
            ] {
                assert_eq!(
                    address_helper(-618, address, access),
                    expected,
                    "In_CanForward({address})"
                );
            }
        }
    }

    // --- ObtainInterfaceList(), ReleaseInterfaceList() and QueryInterfaceTagList() ---

    /// A guest `program` (A6 = the library base) run with `access`; its `D0` and
    /// the runtime.
    fn run_guest(
        words: &[u16],
        access: NetAccess,
        setup: impl FnOnce(&mut FlatMemory),
    ) -> (i32, Runtime<M68kCpu>) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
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
        rt.enable_bsdsocket(access);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        (code, rt)
    }

    /// The names in the `struct List` at `list`, walking it forwards and checking
    /// each node's back pointer.
    fn interface_list_names(mem: &dyn AddressSpace, list: u32) -> Vec<String> {
        let mut names = Vec::new();
        let (mut node, mut prev) = (mem.read_u32(list), list);
        while mem.read_u32(node) != 0 {
            assert_eq!(
                mem.read_u32(node + 4),
                prev,
                "ln_Pred of the node at {node:#x}"
            );
            names.push(
                String::from_utf8(crate::guestmem::read_c_string(mem, mem.read_u32(node + 10)))
                    .unwrap(),
            );
            prev = node;
            node = mem.read_u32(node);
        }
        assert_eq!(node, list + 4, "the list ends at its lh_Tail");
        assert_eq!(mem.read_u32(list + 8), prev, "lh_TailPred is the last node");
        names
    }

    fn obtain_interface_list(access: NetAccess) -> (u32, Runtime<M68kCpu>) {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-462)); // ObtainInterfaceList() -> D0
        words.push(RTS);
        let (list, rt) = run_guest(&words, access, |_| {});
        (list as u32, rt)
    }

    #[test]
    fn end_to_end_the_interface_list_is_empty_with_only_the_loopback_interface() {
        let (list, rt) = obtain_interface_list(NetAccess::Loopback);
        assert_ne!(list, 0);
        // An empty list: its head is its own lh_Tail, its tail-pred its own head.
        assert_eq!(rt.memory().read_u32(list), list + 4);
        assert_eq!(rt.memory().read_u32(list + 8), list);
        assert_eq!(
            interface_list_names(rt.memory(), list),
            Vec::<String>::new()
        );
    }

    #[test]
    fn end_to_end_the_interface_list_names_the_hosts_interfaces_but_not_loopback() {
        let (list, rt) = obtain_interface_list(NetAccess::Host);
        let expected: Vec<String> = listed_interfaces(NetAccess::Host)
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(interface_list_names(rt.memory(), list), expected);
        assert!(
            !expected.iter().any(|n| n.starts_with("lo")),
            "{expected:?}"
        );
    }

    #[test]
    fn end_to_end_releaseinterfacelist_frees_a_list_once_and_ignores_the_rest() {
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-462)); // ObtainInterfaceList() -> D0
        words.push(0x2600); // move.l d0,d3
        for _ in 0..2 {
            // ReleaseInterfaceList(list), twice: the second finds nothing.
            words.extend_from_slice(&[0x2043]); // movea.l d3,a0
            words.extend_from_slice(&jsr_disp16_a6(-456));
        }
        push_move_imm_a(&mut words, 0, 0); // and ReleaseInterfaceList(NULL)
        words.extend_from_slice(&jsr_disp16_a6(-456));
        push_move_imm_a(&mut words, 0, 0x1_9000); // and a pointer that is no list
        words.extend_from_slice(&jsr_disp16_a6(-456));
        words.push(RTS);
        let (_, mut rt) = run_guest(&words, NetAccess::Loopback, |_| {});
        assert!(
            rt.bsdsocket_state_mut().interface_lists.is_empty(),
            "the list was released"
        );
    }

    const IFQ_TEST_TAGS: u32 = 0x1_8000;
    const IFQ_TEST_OUT: u32 = 0x1_9000;
    const NOT_ANSWERED: u32 = 0xDEAD_BEEF;

    /// `QueryInterfaceTagList(name, tags)` with the `(tag, slot)` pairs asking
    /// for their answers in slots of [`IFQ_TEST_OUT`] (16 bytes each, set to
    /// [`NOT_ANSWERED`] first); `D0`, or `Errno()` after it if `then_errno`,
    /// and the runtime.
    fn query_interface(
        access: NetAccess,
        name: Option<&[u8]>,
        asks: &[u32],
        then_errno: bool,
    ) -> (i32, Runtime<M68kCpu>) {
        let name_at = 0x1_8800;
        let mut words = movea_bsdsocket_base_to_a6().to_vec();
        push_move_imm_a(&mut words, 0, if name.is_some() { name_at } else { 0 });
        push_move_imm_a(&mut words, 1, IFQ_TEST_TAGS);
        words.extend_from_slice(&jsr_disp16_a6(-468)); // QueryInterfaceTagList()
        if then_errno {
            words.extend_from_slice(&jsr_disp16_a6(-162)); // Errno()
        }
        words.push(RTS);
        run_guest(&words, access, |mem| {
            for (i, &tag) in asks.iter().enumerate() {
                let slot = IFQ_TEST_OUT + i as u32 * 16;
                mem.write_u32(IFQ_TEST_TAGS + i as u32 * 8, tag);
                mem.write_u32(IFQ_TEST_TAGS + i as u32 * 8 + 4, slot);
                for w in 0..4 {
                    mem.write_u32(slot + w * 4, NOT_ANSWERED);
                }
            }
            mem.write_u32(IFQ_TEST_TAGS + asks.len() as u32 * 8, TAG_DONE);
            if let Some(name) = name {
                crate::guestmem::write_c_string(mem, name_at, name);
            }
        })
    }

    /// The answer slot of the `i`th tag asked for.
    fn ifq_slot(i: u32) -> u32 {
        IFQ_TEST_OUT + i * 16
    }

    fn sockaddr_in_at(mem: &dyn AddressSpace, at: u32) -> (u8, u8, Ipv4Addr) {
        (
            mem.read_u8(at),
            mem.read_u8(at + 1),
            Ipv4Addr::from(mem.read_u32(at + 4)),
        )
    }

    #[test]
    fn end_to_end_queryinterfacetaglist_describes_lo0() {
        let asks = [
            IFQ_ADDRESS,
            IFQ_NETMASK,
            IFQ_BROADCAST_ADDRESS,
            IFQ_DESTINATION_ADDRESS,
            IFQ_MTU,
            IFQ_HARDWARE_MTU,
            IFQ_STATE,
            IFQ_ADDRESS_BIND_TYPE,
            IFQ_METRIC,
            IFQ_HARDWARE_ADDRESS_SIZE,
            IFQ_HARDWARE_ADDRESS,
            IFQ_HARDWARE_TYPE,
            IFQ_BASE + 8, // IFQ_PacketsReceived: nothing to give
            IFQ_PRIMARY_DNS_ADDRESS,
        ];
        let (code, rt) = query_interface(NetAccess::Loopback, Some(b"lo0"), &asks, false);
        assert_eq!(code, 0);
        let mem = rt.memory();
        let sa = |i| sockaddr_in_at(mem, ifq_slot(i));
        assert_eq!(
            sa(0),
            (16, 2, Ipv4Addr::LOCALHOST),
            "IFQ_Address: sin_len, AF_INET, 127.0.0.1"
        );
        assert_eq!(sa(1).2, Ipv4Addr::new(255, 0, 0, 0), "IFQ_NetMask");
        assert_eq!(sa(2).2, Ipv4Addr::UNSPECIFIED, "no broadcast address");
        assert_eq!(sa(3).2, Ipv4Addr::UNSPECIFIED, "no point-to-point partner");
        assert_eq!(mem.read_u32(ifq_slot(4)), 16384, "IFQ_MTU");
        assert_eq!(mem.read_u32(ifq_slot(5)), 16384, "IFQ_HardwareMTU");
        assert_eq!(mem.read_u32(ifq_slot(6)), SM_UP, "IFQ_State");
        assert_eq!(
            mem.read_u32(ifq_slot(7)),
            IFABT_STATIC,
            "lo0's address does not change"
        );
        assert_eq!(mem.read_u32(ifq_slot(8)), 0, "IFQ_Metric");
        // lo0 has no hardware address: the answers to those are left as they were.
        for i in [9, 10, 11, 12] {
            assert_eq!(mem.read_u32(ifq_slot(i)), NOT_ANSWERED, "tag {i}");
        }
        assert_eq!(sa(13).2, Ipv4Addr::UNSPECIFIED, "no name server known");
    }

    #[test]
    fn end_to_end_queryinterfacetaglist_answers_for_the_hosts_own_interface() {
        // The first interface the list names, if the host has one up with an
        // IPv4 address that is not loopback: what the model says is what the
        // guest is told, hardware address included.
        let Some(own) = listed_interfaces(NetAccess::Host).into_iter().next() else {
            return;
        };
        let asks = [
            IFQ_ADDRESS,
            IFQ_NETMASK,
            IFQ_MTU,
            IFQ_HARDWARE_ADDRESS_SIZE,
            IFQ_HARDWARE_ADDRESS,
            IFQ_HARDWARE_TYPE,
        ];
        let (code, rt) = query_interface(NetAccess::Host, Some(own.name.as_bytes()), &asks, false);
        assert_eq!(code, 0, "{own:?}");
        let mem = rt.memory();
        assert_eq!(sockaddr_in_at(mem, ifq_slot(0)).2, own.address);
        assert_eq!(sockaddr_in_at(mem, ifq_slot(1)).2, own.netmask);
        assert_eq!(mem.read_u32(ifq_slot(2)), own.mtu);
        match own.hardware {
            Some(mac) => {
                assert_eq!(
                    mem.read_u32(ifq_slot(3)),
                    48,
                    "an Ethernet address is 48 bits"
                );
                let got: Vec<u8> = (0..6).map(|k| mem.read_u8(ifq_slot(4) + k)).collect();
                assert_eq!(got, mac);
                assert_eq!(mem.read_u32(ifq_slot(5)), S2WIRETYPE_ETHERNET);
            }
            None => {
                for i in [3, 4, 5] {
                    assert_eq!(mem.read_u32(ifq_slot(i)), NOT_ANSWERED, "tag {i}");
                }
            }
        }
    }

    #[test]
    fn end_to_end_queryinterfacetaglist_fails_for_a_bad_name() {
        // NULL and a name longer than 15 characters can name nothing: EINVAL;
        // another name is ENXIO. The result is -1 each time.
        let long = vec![b'x'; 16];
        for (name, errno) in [
            (None, EINVAL),
            (Some(long.as_slice()), EINVAL),
            (Some(b"nosuch0".as_slice()), ENXIO),
        ] {
            let (code, _) = query_interface(NetAccess::Loopback, name, &[IFQ_MTU], false);
            assert_eq!(code, -1, "{name:?}");
            let (e, _) = query_interface(NetAccess::Loopback, name, &[IFQ_MTU], true);
            assert_eq!(e, errno, "{name:?}");
        }
        // And a name that is an interface of the host, only in host mode: lo0
        // is the one interface a loopback-only guest has.
        let (code, _) = query_interface(NetAccess::Loopback, Some(b"en0"), &[IFQ_MTU], false);
        assert_eq!(code, -1);
    }
}
