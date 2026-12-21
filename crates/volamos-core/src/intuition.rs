//! Headless `intuition.library` support provides inspectable screen and
//! window structures, but no rendering or user input. A default public
//! screen is created lazily; windows attach to it, and custom screens
//! are unsupported. Requesters return documented defaults
//! (`AutoRequest`: `TRUE`; `EasyRequestArgs`: `0`). `DisplayAlert`
//! follows `exec.library` alert semantics, and `CurrentTime` reads the
//! host clock.
//!
//! Struct offsets follow NDK 3.2 headers and m68k word alignment.
//! `Layer_Info` is a zeroed region of its real size (102 bytes), and the
//! private `Window` tail after `MoreFlags` is omitted.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext, LibraryTable};
use crate::execlist::{MSGPORT_SIZE, init_msg_port_fields};
use crate::execmem::{MEMF_CLEAR, MEMF_PUBLIC, alloc_mem_block, free_mem_block};
use crate::exectask::host_time_secs_micro;
use crate::guestmem::{GuestHeap, read_c_string, write_c_string};
use crate::lvos::intuition::INTUITION_LVOS;
use crate::memory::AddressSpace;

// ---- struct Screen (intuition/screens.h) -----------------------------

/// `sizeof(struct Screen)`: 346, as in the NDK 3.2 headers and as a real
/// Kickstart 3.1 and 3.2 copy for `GetScreenData` (see [`SCR_LAYERINFO_SIZE`]).
const SCREEN_SIZE: u32 = 346;
const SCR_NEXTSCREEN: u32 = 0;
const SCR_FIRSTWINDOW: u32 = 4;
const SCR_LEFTEDGE: u32 = 8;
const SCR_TOPEDGE: u32 = 10;
const SCR_WIDTH: u32 = 12;
const SCR_HEIGHT: u32 = 14;
const SCR_MOUSEY: u32 = 16;
const SCR_MOUSEX: u32 = 18;
const SCR_FLAGS: u32 = 20;
const SCR_TITLE: u32 = 22;
const SCR_DEFAULTTITLE: u32 = 26;
const SCR_WBORTOP: u32 = 35;
const SCR_WBORLEFT: u32 = 36;
const SCR_WBORRIGHT: u32 = 37;
const SCR_WBORBOTTOM: u32 = 38;
const SCR_FONT: u32 = 40;
/// Byte offset of the embedded `struct ViewPort` within `struct Screen`.
const SCR_VIEWPORT: u32 = 44;
/// Byte offset of the embedded `struct RastPort` within `struct Screen`.
const SCR_RASTPORT: u32 = 84;
/// Byte offset of the embedded `struct BitMap` within `struct Screen`.
const SCR_BITMAP: u32 = 184;
/// Byte offset of the reserved, zeroed `struct Layer_Info` region.
const SCR_LAYERINFO: u32 = 224;
/// `sizeof(struct Layer_Info)`, 102 in the NDK 3.2 headers: the tail of
/// `struct Screen` follows it, so 346 is what `GetScreenData` copies on a
/// real Kickstart 3.1 (40.68) and 3.2 (measured, with a buffer of 512).
const SCR_LAYERINFO_SIZE: u32 = 102;
const SCR_FIRSTGADGET: u32 = 326;
const SCR_DETAILPEN: u32 = 330;
const SCR_BLOCKPEN: u32 = 331;
const SCR_SAVECOLOR0: u32 = 332;
const SCR_BARLAYER: u32 = 334;
const SCR_EXTDATA: u32 = 338;
const SCR_USERDATA: u32 = 342;

/// `WBENCHSCREEN` (`0x0001`), per `intuition/screens.h` -- this
/// runtime's one default screen is always this type.
const WBENCHSCREEN: u16 = 0x0001;

// ---- struct ViewPort (graphics/view.h), embedded in Screen -----------

const VP_NEXT: u32 = 0;
pub(crate) const VP_COLORMAP: u32 = 4;
const VP_DWIDTH: u32 = 24;
const VP_DHEIGHT: u32 = 26;
const VP_MODES: u32 = 32;
const VP_RASINFO: u32 = 36;

// ---- struct RastPort (graphics/rastport.h), embedded in Screen -------

/// `sizeof(struct RastPort)`.
const RASTPORT_SIZE: u32 = 100;
const RP_LAYER: u32 = 0;
const RP_BITMAP: u32 = 4;

// ---- struct BitMap (graphics/gfx.h), embedded in Screen ---------------

const BM_BYTESPERROW: u32 = 0;
const BM_ROWS: u32 = 2;
const BM_FLAGS: u32 = 4;
const BM_DEPTH: u32 = 5;

// ---- struct Window (intuition/intuition.h) -----------------------------

/// `sizeof(struct Window)` through the public `MoreFlags` field.
const WINDOW_SIZE: u32 = 136;
const WIN_NEXTWINDOW: u32 = 0;
const WIN_LEFTEDGE: u32 = 4;
const WIN_TOPEDGE: u32 = 6;
const WIN_WIDTH: u32 = 8;
const WIN_HEIGHT: u32 = 10;
const WIN_MOUSEY: u32 = 12;
const WIN_MOUSEX: u32 = 14;
const WIN_MINWIDTH: u32 = 16;
const WIN_MINHEIGHT: u32 = 18;
const WIN_MAXWIDTH: u32 = 20;
const WIN_MAXHEIGHT: u32 = 22;
const WIN_FLAGS: u32 = 24;
const WIN_MENUSTRIP: u32 = 28;
const WIN_TITLE: u32 = 32;
const WIN_FIRSTREQUEST: u32 = 36;
const WIN_DMREQUEST: u32 = 40;
const WIN_REQCOUNT: u32 = 44;
const WIN_WSCREEN: u32 = 46;
const WIN_RPORT: u32 = 50;
const WIN_BORDERLEFT: u32 = 54;
const WIN_BORDERTOP: u32 = 55;
const WIN_BORDERRIGHT: u32 = 56;
const WIN_BORDERBOTTOM: u32 = 57;
const WIN_BORDERRPORT: u32 = 58;
const WIN_FIRSTGADGET: u32 = 62;
const WIN_PARENT: u32 = 66;
const WIN_DESCENDANT: u32 = 70;
const WIN_POINTER: u32 = 74;
const WIN_PTRHEIGHT: u32 = 78;
const WIN_PTRWIDTH: u32 = 79;
const WIN_XOFFSET: u32 = 80;
const WIN_YOFFSET: u32 = 81;
const WIN_IDCMPFLAGS: u32 = 82;
const WIN_USERPORT: u32 = 86;
const WIN_WINDOWPORT: u32 = 90;
const WIN_MESSAGEKEY: u32 = 94;
const WIN_DETAILPEN: u32 = 98;
const WIN_BLOCKPEN: u32 = 99;
const WIN_CHECKMARK: u32 = 100;
const WIN_SCREENTITLE: u32 = 104;
const WIN_GZZMOUSEX: u32 = 108;
const WIN_GZZMOUSEY: u32 = 110;
const WIN_GZZWIDTH: u32 = 112;
const WIN_GZZHEIGHT: u32 = 114;
const WIN_EXTDATA: u32 = 116;
const WIN_USERDATA: u32 = 120;
const WIN_WLAYER: u32 = 124;
const WIN_IFONT: u32 = 128;
const WIN_MOREFLAGS: u32 = 132;

// ---- struct NewWindow (intuition/intuition.h), OpenWindow's input -----

const NW_LEFTEDGE: u32 = 0;
const NW_TOPEDGE: u32 = 2;
const NW_WIDTH: u32 = 4;
const NW_HEIGHT: u32 = 6;
const NW_DETAILPEN: u32 = 8;
const NW_BLOCKPEN: u32 = 9;
const NW_IDCMPFLAGS: u32 = 10;
const NW_FLAGS: u32 = 14;
const NW_FIRSTGADGET: u32 = 18;
const NW_CHECKMARK: u32 = 22;
const NW_TITLE: u32 = 26;
const NW_SCREEN: u32 = 30;

/// `BOOL` `TRUE`, per `<exec/types.h>`.
const DTRUE: u32 = 1;

/// Host-side state: the lazily allocated default screen address, whether the
/// Workbench is open, and how many windows are open on the screen.
pub struct IntuitionState {
    default_screen: Option<u32>,
    /// What `OpenWorkBench`/`CloseWorkBench` toggle. A booted system has its
    /// Workbench open, so this starts `true`.
    workbench_open: bool,
    /// The windows `OpenWindow` has made and `CloseWindow` has not closed,
    /// which keep `CloseWorkBench` from closing the screen.
    open_windows: std::collections::HashSet<u32>,
}

impl IntuitionState {
    pub fn new() -> Self {
        Self {
            default_screen: None,
            workbench_open: true,
            open_windows: std::collections::HashSet::new(),
        }
    }
}

impl Default for IntuitionState {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the default public screen (`"Workbench"`, 640x200x1),
/// allocating and initializing it on first use.
fn ensure_default_screen<M: AddressSpace>(
    state: &mut IntuitionState,
    heap: &mut GuestHeap,
    mem: &mut M,
) -> u32 {
    if let Some(addr) = state.default_screen {
        return addr;
    }
    let screen = heap
        .alloc(&mut *mem, SCREEN_SIZE)
        .expect("guest heap has room for the one default Screen");

    let title_bytes = b"Workbench Screen";
    let title_addr = heap
        .alloc(&mut *mem, title_bytes.len() as u32 + 1)
        .expect("guest heap has room for the screen title string");
    write_c_string(mem, title_addr, title_bytes);

    mem.write_u32(screen + SCR_NEXTSCREEN, 0);
    mem.write_u32(screen + SCR_FIRSTWINDOW, 0);
    mem.write_u16(screen + SCR_LEFTEDGE, 0);
    mem.write_u16(screen + SCR_TOPEDGE, 0);
    mem.write_u16(screen + SCR_WIDTH, 640);
    mem.write_u16(screen + SCR_HEIGHT, 200);
    mem.write_u16(screen + SCR_MOUSEY, 0);
    mem.write_u16(screen + SCR_MOUSEX, 0);
    mem.write_u16(screen + SCR_FLAGS, WBENCHSCREEN);
    mem.write_u32(screen + SCR_TITLE, title_addr);
    mem.write_u32(screen + SCR_DEFAULTTITLE, title_addr);
    mem.write_u8(screen + SCR_WBORTOP, 0);
    mem.write_u8(screen + SCR_WBORLEFT, 0);
    mem.write_u8(screen + SCR_WBORRIGHT, 0);
    mem.write_u8(screen + SCR_WBORBOTTOM, 0);
    mem.write_u32(screen + SCR_FONT, 0);

    // ViewPort: a ColorMap with the Workbench's colours but no copper
    // lists, and honest dimensions.
    let colormap = crate::graphics::alloc_default_colormap(heap, mem);
    let vp = screen + SCR_VIEWPORT;
    mem.write_u32(vp + VP_NEXT, 0);
    mem.write_u32(vp + VP_COLORMAP, colormap);
    mem.write_u16(vp + VP_DWIDTH, 640);
    mem.write_u16(vp + VP_DHEIGHT, 200);
    mem.write_u16(vp + VP_MODES, 0);
    mem.write_u32(vp + VP_RASINFO, 0);

    // RastPort: no Layer (no layers.library here), BitMap points at
    // this same Screen's own embedded BitMap below.
    let rp = screen + SCR_RASTPORT;
    mem.write_u32(rp + RP_LAYER, 0);
    mem.write_u32(rp + RP_BITMAP, screen + SCR_BITMAP);

    // BitMap: one bitplane, 640/8 = 80 bytes/row, 200 rows -- honest
    // geometry, but Planes[] stays all-NULL (nothing to render into or
    // read back).
    let bm = screen + SCR_BITMAP;
    mem.write_u16(bm + BM_BYTESPERROW, 80);
    mem.write_u16(bm + BM_ROWS, 200);
    mem.write_u8(bm + BM_FLAGS, 0);
    mem.write_u8(bm + BM_DEPTH, 1);

    // Zero the reserved Layer_Info blob (102 bytes, not a multiple of 4).
    for off in (0..SCR_LAYERINFO_SIZE).step_by(2) {
        mem.write_u16(screen + SCR_LAYERINFO + off, 0);
    }
    mem.write_u32(screen + SCR_FIRSTGADGET, 0);
    mem.write_u8(screen + SCR_DETAILPEN, 0);
    mem.write_u8(screen + SCR_BLOCKPEN, 1);
    mem.write_u16(screen + SCR_SAVECOLOR0, 0);
    mem.write_u32(screen + SCR_BARLAYER, 0);
    mem.write_u32(screen + SCR_EXTDATA, 0);
    mem.write_u32(screen + SCR_USERDATA, 0);

    state.default_screen = Some(screen);
    screen
}

/// `AT_DeadEnd` (bit 31, `0x80000000`), per `<exec/alerts.h>` -- same
/// meaning and value as `crate::exectask::AT_DEAD_END`, duplicated here
/// (rather than made `pub(crate)` there and imported) since it's a
/// small, self-contained fact this module needs independently, not a
/// shared piece of exec-task state.
const AT_DEAD_END: u32 = 0x8000_0000;

/// `DisplayAlert` (`D0` = `alertNumber`, `A0` = `string` `CString*`,
/// `D1` = `height`, ignored because this runtime has no display.
/// `D0` = `TRUE` for recoverable alerts; dead-end alerts fail dispatch.
fn display_alert_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let alert_num = ctx.cpu.data_register(DataRegister(0));
    let string_ptr = ctx.cpu.address_register(AddressRegister(0));
    let message = crate::guestmem::read_c_string(ctx.mem, string_ptr);
    let message = String::from_utf8_lossy(&message);
    let dead_end = alert_num & AT_DEAD_END != 0;
    eprintln!(
        "volamos: DisplayAlert({alert_num:#010x}): {} -- {message:?}",
        if dead_end {
            "AT_DeadEnd"
        } else {
            "AT_Recovery"
        }
    );
    if dead_end {
        return Err(DispatchError::HandlerFailed {
            library: "intuition.library".to_string(),
            lvo: -90,
            handler_name: "DisplayAlert".to_string(),
            message: format!(
                "DisplayAlert({alert_num:#010x}, {message:?}): AT_DeadEnd set -- the guest \
                 has declared system integrity can no longer be guaranteed; a real machine \
                 would reboot or hang here rather than return to the caller"
            ),
        });
    }
    ctx.cpu.set_data_register(DataRegister(0), 1);
    Ok(())
}

/// `AutoRequest` (`A0` = window, `A1`/`A2`/`A3` = body/positive/negative
/// `IntuiText*`, `D0`-`D3` = flags/width/height, all ignored. `D0` is
/// always `TRUE` because this runtime has no display or user input.
fn auto_request_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 1);
    Ok(())
}

/// `EasyRequestArgs` (`A0` = window, `A1` = `struct EasyStruct*`, `A2` =
/// `IDCMP` pointer, `A3` = args -- all ignored). `D0` = `0` (the
/// documented "leftmost gadget" result) unconditionally.
fn easy_request_args_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// `GetScreenData` (`A0` = buffer, `D0` = buffer size, `D1` = screen
/// type, `A1` = screen -- `D1`/`A1` ignored, this runtime has only the
/// one default screen regardless of requested type). Copies
/// `min(size, sizeof(struct Screen))` bytes of the default screen into
/// the buffer; `D0` = `TRUE`.
///
/// **`size` is the low word of `D0`.** A real Kickstart 3.1 (40.68) and 3.2
/// ignore the high word: measured in Copperline with `D0` = `$FFFF0014` and
/// a 512-byte buffer, 20 bytes were written, not 346, and `$FFFF0000` wrote
/// none. Programs that set the size with `move.w #n,d0` leave whatever the
/// last call returned above it (Shogun's door passes 190 that way, over a
/// 192-byte stack frame, and a copy of the whole struct overwrote its return
/// address). A size over `sizeof(struct Screen)` (346) copies 346.
fn get_screen_data_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let buffer = ctx.cpu.address_register(AddressRegister(0));
    let size = ctx.cpu.data_register(DataRegister(0)) & 0xFFFF;
    let screen = ensure_default_screen(ctx.intuition, ctx.heap, ctx.mem);
    let copy_len = size.min(SCREEN_SIZE);
    for off in 0..copy_len {
        let byte = ctx.mem.read_u8(screen + off);
        ctx.mem.write_u8(buffer + off, byte);
    }
    ctx.cpu.set_data_register(DataRegister(0), DTRUE);
    Ok(())
}

/// `LockPubScreen` (`A0` = `CONST_STRPTR` screen name, or `NULL` for
/// the default public screen). Returns the default screen's address
/// for `NULL` or the exact name `"Workbench"`; other names return `NULL`.
fn lock_pub_screen_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.address_register(AddressRegister(0));
    let matches_default = if name_ptr == 0 {
        true
    } else {
        let name = read_c_string(ctx.mem, name_ptr);
        name == b"Workbench"
    };
    let result = if matches_default {
        ensure_default_screen(ctx.intuition, ctx.heap, ctx.mem)
    } else {
        0
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

/// `UnlockPubScreen` (`A0` = name, ignored; `A1` = screen). No-op;
/// this runtime does not track screen locks.
fn unlock_pub_screen_handler<C: Cpu>(
    _ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    Ok(())
}

/// `OpenWindow` (`A0` = `struct NewWindow*`). Allocates a real `struct
/// Window`, attached to `NewWindow.Screen` if given (must be the
/// default screen -- there is no other), otherwise to the default
/// screen itself. `RPort` is a fresh `struct RastPort` pointed at the
/// window's screen's `BitMap`; `UserPort`/`WindowPort` are a real
/// no-op `struct MsgPort` (see [`crate::execlist`]'s `GetMsg`/
/// `WaitPort` -- it will simply never receive an `IntuiMessage`, there
/// being no user input to report). `D0` = the new `Window*`, or `0` if
/// guest-heap allocation fails.
fn open_window_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let new_window = ctx.cpu.address_register(AddressRegister(0));

    let left_edge = ctx.mem.read_u16(new_window + NW_LEFTEDGE);
    let top_edge = ctx.mem.read_u16(new_window + NW_TOPEDGE);
    let width = ctx.mem.read_u16(new_window + NW_WIDTH);
    let height = ctx.mem.read_u16(new_window + NW_HEIGHT);
    let detail_pen = ctx.mem.read_u8(new_window + NW_DETAILPEN);
    let block_pen = ctx.mem.read_u8(new_window + NW_BLOCKPEN);
    let idcmp_flags = ctx.mem.read_u32(new_window + NW_IDCMPFLAGS);
    let flags = ctx.mem.read_u32(new_window + NW_FLAGS);
    let first_gadget = ctx.mem.read_u32(new_window + NW_FIRSTGADGET);
    let check_mark = ctx.mem.read_u32(new_window + NW_CHECKMARK);
    let title = ctx.mem.read_u32(new_window + NW_TITLE);
    let requested_screen = ctx.mem.read_u32(new_window + NW_SCREEN);

    let default_screen = ensure_default_screen(ctx.intuition, ctx.heap, ctx.mem);
    // This runtime only ever has the one real screen -- see this
    // function's own doc ("must be the default screen -- there is no
    // other"). A non-zero NewWindow.Screen that isn't *that* address
    // is necessarily a stray/uninitialized pointer, not a second real
    // screen: trusting it blindly would compute RastPort.BitMap as
    // garbage_pointer + SCR_BITMAP and hand back a Window built on it.
    // Fail the same clean way every other allocation failure in this
    // handler already does, rather than silently misusing it.
    if requested_screen != 0 && requested_screen != default_screen {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let wscreen = default_screen;

    let Ok(window) = ctx.heap.alloc(&mut *ctx.mem, WINDOW_SIZE) else {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    let Ok(rport) = ctx.heap.alloc(&mut *ctx.mem, RASTPORT_SIZE) else {
        ctx.heap
            .free(window)
            .expect("just-allocated Window is live");
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };
    let Ok(user_port) = ctx.heap.alloc(&mut *ctx.mem, MSGPORT_SIZE) else {
        ctx.heap
            .free(rport)
            .expect("just-allocated RastPort is live");
        ctx.heap
            .free(window)
            .expect("just-allocated Window is live");
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    };

    // A window on the Workbench screen opens it if it was closed (measured
    // on Kickstart 3.1 and 3.2: after `CloseWorkBench`, `OpenWindow` and
    // `CloseWindow`, `CloseWorkBench` was `TRUE` again).
    ctx.intuition.open_windows.insert(window);
    ctx.intuition.workbench_open = true;
    ctx.mem.write_u32(rport + RP_LAYER, 0);
    ctx.mem.write_u32(rport + RP_BITMAP, wscreen + SCR_BITMAP);
    init_msg_port_fields(ctx.mem, user_port, ctx.current_task);

    ctx.mem.write_u32(window + WIN_NEXTWINDOW, 0);
    ctx.mem.write_u16(window + WIN_LEFTEDGE, left_edge);
    ctx.mem.write_u16(window + WIN_TOPEDGE, top_edge);
    ctx.mem.write_u16(window + WIN_WIDTH, width);
    ctx.mem.write_u16(window + WIN_HEIGHT, height);
    ctx.mem.write_u16(window + WIN_MOUSEY, 0);
    ctx.mem.write_u16(window + WIN_MOUSEX, 0);
    ctx.mem.write_u16(window + WIN_MINWIDTH, width);
    ctx.mem.write_u16(window + WIN_MINHEIGHT, height);
    ctx.mem.write_u16(window + WIN_MAXWIDTH, width);
    ctx.mem.write_u16(window + WIN_MAXHEIGHT, height);
    ctx.mem.write_u32(window + WIN_FLAGS, flags);
    ctx.mem.write_u32(window + WIN_MENUSTRIP, 0);
    ctx.mem.write_u32(window + WIN_TITLE, title);
    ctx.mem.write_u32(window + WIN_FIRSTREQUEST, 0);
    ctx.mem.write_u32(window + WIN_DMREQUEST, 0);
    ctx.mem.write_u16(window + WIN_REQCOUNT, 0);
    ctx.mem.write_u32(window + WIN_WSCREEN, wscreen);
    ctx.mem.write_u32(window + WIN_RPORT, rport);
    ctx.mem.write_u8(window + WIN_BORDERLEFT, 0);
    ctx.mem.write_u8(window + WIN_BORDERTOP, 0);
    ctx.mem.write_u8(window + WIN_BORDERRIGHT, 0);
    ctx.mem.write_u8(window + WIN_BORDERBOTTOM, 0);
    ctx.mem.write_u32(window + WIN_BORDERRPORT, 0);
    ctx.mem.write_u32(window + WIN_FIRSTGADGET, first_gadget);
    ctx.mem.write_u32(window + WIN_PARENT, 0);
    ctx.mem.write_u32(window + WIN_DESCENDANT, 0);
    ctx.mem.write_u32(window + WIN_POINTER, 0);
    ctx.mem.write_u8(window + WIN_PTRHEIGHT, 0);
    ctx.mem.write_u8(window + WIN_PTRWIDTH, 0);
    ctx.mem.write_u8(window + WIN_XOFFSET, 0);
    ctx.mem.write_u8(window + WIN_YOFFSET, 0);
    ctx.mem.write_u32(window + WIN_IDCMPFLAGS, idcmp_flags);
    ctx.mem.write_u32(window + WIN_USERPORT, user_port);
    ctx.mem.write_u32(window + WIN_WINDOWPORT, user_port);
    ctx.mem.write_u32(window + WIN_MESSAGEKEY, 0);
    ctx.mem.write_u8(window + WIN_DETAILPEN, detail_pen);
    ctx.mem.write_u8(window + WIN_BLOCKPEN, block_pen);
    ctx.mem.write_u32(window + WIN_CHECKMARK, check_mark);
    ctx.mem.write_u32(window + WIN_SCREENTITLE, 0);
    ctx.mem.write_u16(window + WIN_GZZMOUSEX, 0);
    ctx.mem.write_u16(window + WIN_GZZMOUSEY, 0);
    ctx.mem.write_u16(window + WIN_GZZWIDTH, width);
    ctx.mem.write_u16(window + WIN_GZZHEIGHT, height);
    ctx.mem.write_u32(window + WIN_EXTDATA, 0);
    ctx.mem.write_u32(window + WIN_USERDATA, 0);
    ctx.mem.write_u32(window + WIN_WLAYER, 0);
    ctx.mem.write_u32(window + WIN_IFONT, 0);
    ctx.mem.write_u32(window + WIN_MOREFLAGS, 0);

    ctx.cpu.set_data_register(DataRegister(0), window);
    Ok(())
}

/// `CloseWindow` (`A0` = `struct Window*`). Frees the `Window`, its
/// `RastPort`, and its `UserPort` allocated by
/// [`open_window_handler`]. `NULL` is a legal no-op, matching this
/// runtime's other `Close*` handlers' convention.
fn close_window_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let window = ctx.cpu.address_register(AddressRegister(0));
    if window == 0 {
        return Ok(());
    }
    let rport = ctx.mem.read_u32(window + WIN_RPORT);
    let user_port = ctx.mem.read_u32(window + WIN_USERPORT);
    // Not open any more, whether or not the frees below go through.
    ctx.intuition.open_windows.remove(&window);
    let fail =
        |what: &str, addr: u32, e: crate::guestmem::GuestHeapError| DispatchError::HandlerFailed {
            library: "intuition.library".to_string(),
            lvo: -72,
            handler_name: "CloseWindow".to_string(),
            message: format!("CloseWindow({window:#010x}): freeing {what} at {addr:#010x}: {e}"),
        };
    ctx.heap
        .free(user_port)
        .map_err(|e| fail("UserPort", user_port, e))?;
    ctx.heap
        .free(rport)
        .map_err(|e| fail("RastPort", rport, e))?;
    ctx.heap
        .free(window)
        .map_err(|e| fail("Window", window, e))?;
    Ok(())
}

/// `sizeof(struct Preferences)` in the NDK 3.2 headers.
const PREFS_SIZE: u32 = 232;

/// The `struct Preferences` a real Kickstart 3.1 (40.68) and 3.2 give from
/// `GetPrefs` right after a boot from ROM, with no `Preferences` saved on
/// the boot volume: the same 232 bytes on both, read back in Copperline.
#[rustfmt::skip]
const DEFAULT_PREFS: [u8; PREFS_SIZE as usize] = [
    0x09, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC3, 0x50, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x09, 0x27, 0xC0, 0x00, 0x00, 0x00, 0x01, 0x00, 0x07, 0xA1, 0x20, 0x00, 0x00, 0x00, 0x00,
    0xC0, 0x00, 0x40, 0x00, 0x70, 0x00, 0xB0, 0x00, 0x3C, 0x00, 0x4C, 0x00, 0x3F, 0x00, 0x43, 0x00,
    0x1F, 0xC0, 0x20, 0xC0, 0x1F, 0xC0, 0x20, 0x00, 0x0F, 0x00, 0x11, 0x00, 0x0D, 0x80, 0x12, 0x80,
    0x04, 0xC0, 0x09, 0x40, 0x04, 0x60, 0x08, 0xA0, 0x00, 0x20, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x0E, 0x44, 0x00, 0x00, 0x0E, 0xEC, 0x00, 0x01, 0x0A, 0xAA,
    0x00, 0x00, 0x0F, 0xFF, 0x06, 0x8B, 0x00, 0x00, 0x00, 0x81, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x07,
    0x67, 0x65, 0x6E, 0x65, 0x72, 0x69, 0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x4B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x02,
    0x00, 0x20, 0x00, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// `GetPrefs` (`A0` = buffer, `D0` = size): copies the system `Preferences`
/// into the buffer, `min(size, 232)` bytes, and returns the buffer.
///
/// (A size above `$FFFF` is read as its low word, so `$00010000` copies
/// nothing. On Kickstart 3.1 it would copy 232 and on 3.2 nothing; no
/// program passes such a size on purpose, and the low word is the one that
/// can't write past a buffer sized by a `move.w`.)
///
/// This runtime has one, the defaults a freshly booted Kickstart has
/// ([`DEFAULT_PREFS`]); nothing sets `Preferences` here. The size is taken
/// from the low word of `D0`, as `GetScreenData`'s is: a real Kickstart 3.2
/// does the same (with a garbage high word, `$00010014` copied 20 bytes),
/// where 3.1 takes all of `D0` (and copied 232), which a program that sets
/// the size with `move.w` should not rely on either way.
fn get_prefs_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let buffer = ctx.cpu.address_register(AddressRegister(0));
    let size = ctx.cpu.data_register(DataRegister(0)) & 0xFFFF;
    for (off, byte) in DEFAULT_PREFS.iter().take(size as usize).enumerate() {
        ctx.mem.write_u8(buffer + off as u32, *byte);
    }
    ctx.cpu.set_data_register(DataRegister(0), buffer);
    Ok(())
}

/// `CloseWorkBench` (no arguments): `TRUE` if the Workbench screen was open
/// and is now closed, `FALSE` if it was already closed or has a window open
/// on it. Measured on Kickstart 3.1 (40.68) and 3.2 in Copperline:
/// `FALSE` when already closed (as in a boot from ROM), `FALSE` with a
/// window open, `TRUE` once it is closed. Nothing is drawn here: the one
/// default screen stays, and `LockPubScreen`/`GetScreenData` go on working
/// as they do on a real one with the Workbench closed.
fn close_workbench_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let state = &mut *ctx.intuition;
    let closed = state.workbench_open && state.open_windows.is_empty();
    if closed {
        state.workbench_open = false;
    }
    ctx.cpu
        .set_data_register(DataRegister(0), if closed { DTRUE } else { 0 });
    Ok(())
}

/// `OpenWorkBench` (no arguments): opens the Workbench screen if it is closed
/// and returns it, the same address every time and as `LockPubScreen(NULL)`
/// gives (measured on Kickstart 3.1 and 3.2).
fn open_workbench_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let screen = ensure_default_screen(ctx.intuition, ctx.heap, ctx.mem);
    ctx.intuition.workbench_open = true;
    ctx.cpu.set_data_register(DataRegister(0), screen);
    Ok(())
}

/// `CurrentTime` (`A0` = `ULONG*` seconds out-param, `A1` = `ULONG*`
/// micros out-param). No return value; both outputs use the Amiga epoch.
fn current_time_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let seconds_ptr = ctx.cpu.address_register(AddressRegister(0));
    let micros_ptr = ctx.cpu.address_register(AddressRegister(1));
    let (secs, micro) = host_time_secs_micro();
    ctx.mem.write_u32(seconds_ptr, secs);
    ctx.mem.write_u32(micros_ptr, micro);
    Ok(())
}

/// `sizeof(struct Remember)` (NDK `intuition/intuition.h`): `NextRemember`
/// (0), `RememberSize` (4), `Memory` (8).
const REMEMBER_SIZE: u32 = 12;
const REM_NEXT: u32 = 0;
const REM_SIZE: u32 = 4;
const REM_MEMORY: u32 = 8;

/// `AllocRemember` (`A0` = `struct Remember **` key, `D0` = size, `D1` =
/// `AllocMem` requirements): `AllocMem` for the block, plus a `struct
/// Remember` node (public memory, cleared) linked at the head of the list
/// the key points to, recording the size and address (NDK 3.2
/// `intuition.doc`). `D0` = the block, or `0` -- the list unchanged -- when
/// either allocation fails, and the block is given back if only the node
/// failed. Found needed by ACE 3.0.1's compiler, which keeps its own memory
/// in a Remember list.
fn alloc_remember_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let key = ctx.cpu.address_register(AddressRegister(0));
    let size = ctx.cpu.data_register(DataRegister(0));
    let requirements = ctx.cpu.data_register(DataRegister(1));

    if key == 0 {
        // No list to link into: nothing to allocate for.
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let block = alloc_mem_block(ctx, size, requirements);
    if block == 0 {
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    let node = alloc_mem_block(ctx, REMEMBER_SIZE, MEMF_PUBLIC | MEMF_CLEAR);
    if node == 0 {
        free_mem_block(ctx, block, size)?;
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return Ok(());
    }
    ctx.mem.write_u32(node + REM_NEXT, ctx.mem.read_u32(key));
    ctx.mem.write_u32(node + REM_SIZE, size);
    ctx.mem.write_u32(node + REM_MEMORY, block);
    ctx.mem.write_u32(key, node);
    ctx.cpu.set_data_register(DataRegister(0), block);
    Ok(())
}

/// `FreeRemember` (`A0` = `struct Remember **` key, `D0` = `ReallyForget`):
/// frees every node on the list, and with `ReallyForget` (a `BOOL`: the low
/// word) the memory they describe too. The key is left `NULL`, so a second
/// call, or one on a key never used, frees nothing; the autodoc does not
/// say, but it keeps a `FreeRemember(&key, TRUE)` after a
/// `FreeRemember(&key, FALSE)` from walking freed nodes.
fn free_remember_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let key = ctx.cpu.address_register(AddressRegister(0));
    let really_forget = ctx.cpu.data_register(DataRegister(0)) & 0xFFFF != 0;
    if key == 0 {
        return Ok(());
    }
    let mut node = ctx.mem.read_u32(key);
    ctx.mem.write_u32(key, 0);
    // A block or node that cannot be freed (the guest freed it itself, or
    // changed RememberSize) is reported, but only after the rest of the list
    // has been freed: the key is already cleared, so nothing else could.
    let mut failure = None;
    while node != 0 {
        let next = ctx.mem.read_u32(node + REM_NEXT);
        let size = ctx.mem.read_u32(node + REM_SIZE);
        let block = ctx.mem.read_u32(node + REM_MEMORY);
        if really_forget
            && block != 0
            && let Err(e) = free_mem_block(ctx, block, size)
        {
            failure.get_or_insert(e);
        }
        if let Err(e) = free_mem_block(ctx, node, REMEMBER_SIZE) {
            failure.get_or_insert(e);
        }
        node = next;
    }
    failure.map_or(Ok(()), Err)
}

/// Registers this module's `intuition.library` handlers, looked up by
/// name through [`INTUITION_LVOS`], following
/// [`crate::execmem::register_execmem_handlers`]'s registration
/// pattern. Called unconditionally from
/// [`crate::dispatch::Runtime::new`] -- `intuition.library` is a
/// [`crate::dispatch::STANDARD_WORKBENCH_LIBRARIES`] member (always
/// present, matching real KS/WB 3.1 ROM-resident behavior).
pub fn register_intuition_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    crate::dispatch::INTUITION_LIBRARY_BASE,
                    INTUITION_LVOS,
                    "intuition.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in INTUITION_LVOS: {e}", $name));
        };
    }
    reg!("DisplayAlert", display_alert_handler::<C>);
    reg!("AutoRequest", auto_request_handler::<C>);
    reg!("EasyRequestArgs", easy_request_args_handler::<C>);
    reg!("GetScreenData", get_screen_data_handler::<C>);
    reg!("GetPrefs", get_prefs_handler::<C>);
    reg!("AllocRemember", alloc_remember_handler::<C>);
    reg!("FreeRemember", free_remember_handler::<C>);
    reg!("CloseWorkBench", close_workbench_handler::<C>);
    reg!("OpenWorkBench", open_workbench_handler::<C>);
    reg!("CurrentTime", current_time_handler::<C>);
    reg!("LockPubScreen", lock_pub_screen_handler::<C>);
    reg!("UnlockPubScreen", unlock_pub_screen_handler::<C>);
    reg!("OpenWindow", open_window_handler::<C>);
    reg!("CloseWindow", close_window_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{INTUITION_LIBRARY_BASE, Runtime, StartConfig};
    use crate::memory::FlatMemory;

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
    fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
        [0x4EAE, disp as u16]
    }
    const RTS: u16 = 0x4E75;

    fn movea_intuition_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (INTUITION_LIBRARY_BASE >> 16) as u16,
            INTUITION_LIBRARY_BASE as u16,
        ]
    }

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

    fn intuition_program(words: &[u16]) -> Runtime<M68kCpu> {
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(words);
        runtime_with_program(&full)
    }

    const REMEMBER_KEY: u32 = 0x1_8000;

    /// `AllocRemember(&KEY, size, flags)` for each size, then, if given,
    /// `FreeRemember(&KEY, really_forget)`.
    fn remember_program(sizes: &[u32], free: Option<bool>) -> Runtime<M68kCpu> {
        remember_program_d0(sizes, free.map(u32::from), false)
    }

    /// As [`remember_program`], with the raw `D0` of `FreeRemember`, and the
    /// call made twice if `twice`.
    fn remember_program_d0(sizes: &[u32], free: Option<u32>, twice: bool) -> Runtime<M68kCpu> {
        let mut words = Vec::new();
        for &size in sizes {
            words.extend_from_slice(&[
                move_imm_to_a(0),
                (REMEMBER_KEY >> 16) as u16,
                REMEMBER_KEY as u16,
                move_imm_to_d(0),
                (size >> 16) as u16,
                size as u16,
                move_imm_to_d(1),
                1, // MEMF_PUBLIC | MEMF_CLEAR
                1,
            ]);
            words.extend_from_slice(&jsr_disp16_a6(-396));
        }
        if let Some(d0) = free {
            for _ in 0..if twice { 2 } else { 1 } {
                words.extend_from_slice(&[
                    move_imm_to_a(0),
                    (REMEMBER_KEY >> 16) as u16,
                    REMEMBER_KEY as u16,
                    move_imm_to_d(0),
                    (d0 >> 16) as u16,
                    d0 as u16,
                ]);
                words.extend_from_slice(&jsr_disp16_a6(-408));
            }
        }
        words.push(RTS);
        intuition_program(&words)
    }

    /// The nodes a run of `sizes` left on the list: `(node, size, block)`,
    /// newest first.
    fn remember_chain(rt: &Runtime<M68kCpu>) -> Vec<(u32, u32, u32)> {
        let mut chain = Vec::new();
        let mut node = rt.memory().read_u32(REMEMBER_KEY);
        while node != 0 {
            chain.push((
                node,
                rt.memory().read_u32(node + REM_SIZE),
                rt.memory().read_u32(node + REM_MEMORY),
            ));
            node = rt.memory().read_u32(node + REM_NEXT);
        }
        chain
    }

    #[test]
    fn alloc_remember_links_each_block_at_the_head_of_the_key_list() {
        let mut rt = remember_program(&[100, 5000], None);
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let chain = remember_chain(&rt);
        assert_eq!(chain.len(), 2);
        assert_eq!((chain[0].1, chain[1].1), (5000, 100), "newest first");
        for (node, size, block) in &chain {
            assert_eq!(
                rt.heap_mut().size_of_live_alloc(*block),
                Some(round8(*size))
            );
            assert_eq!(rt.heap_mut().size_of_live_alloc(*node), Some(16));
        }
        assert_ne!(chain[0].2, chain[1].2);
    }

    fn round8(n: u32) -> u32 {
        n.next_multiple_of(8)
    }

    #[test]
    fn free_remember_true_frees_nodes_and_blocks_and_clears_the_key() {
        let mut rt = remember_program(&[100, 5000], None);
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let chain = remember_chain(&rt);

        let mut rt = remember_program(&[100, 5000], Some(true));
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        assert_eq!(rt.memory().read_u32(REMEMBER_KEY), 0, "key cleared");
        for (node, _, block) in &chain {
            assert_eq!(rt.heap_mut().size_of_live_alloc(*node), None, "node freed");
            assert_eq!(
                rt.heap_mut().size_of_live_alloc(*block),
                None,
                "block freed"
            );
        }
    }

    #[test]
    fn free_remember_false_frees_only_the_nodes() {
        let mut rt = remember_program(&[100, 5000], None);
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let chain = remember_chain(&rt);

        let mut rt = remember_program(&[100, 5000], Some(false));
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        assert_eq!(rt.memory().read_u32(REMEMBER_KEY), 0, "key cleared");
        for (node, size, block) in &chain {
            assert_eq!(rt.heap_mut().size_of_live_alloc(*node), None, "node freed");
            assert_eq!(
                rt.heap_mut().size_of_live_alloc(*block),
                Some(round8(*size)),
                "the caller keeps its memory"
            );
        }
    }

    #[test]
    fn free_remember_only_the_low_word_of_d0_is_the_bool_and_a_second_call_frees_nothing() {
        let mut rt = remember_program(&[100], None);
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let chain = remember_chain(&rt);

        // D0 = $10000: the BOOL (low word) is FALSE, so the block stays.
        let mut rt = remember_program_d0(&[100], Some(0x1_0000), true);
        rt.run(&mut Vec::new(), None)
            .expect("the second call must not walk the freed list");
        assert_eq!(rt.memory().read_u32(REMEMBER_KEY), 0);
        assert_eq!(
            rt.heap_mut().size_of_live_alloc(chain[0].2),
            Some(round8(100)),
            "block kept"
        );
    }

    #[test]
    fn alloc_remember_with_a_null_key_returns_null_without_touching_low_memory() {
        let words = [
            move_imm_to_a(0),
            0,
            0, // A0 = NULL key
            move_imm_to_d(0),
            0,
            16,
            move_imm_to_d(1),
            0,
            0,
        ];
        let mut full = words.to_vec();
        full.extend_from_slice(&jsr_disp16_a6(-396));
        full.push(RTS);
        let mut rt = intuition_program(&full);
        let before = rt.memory().read_u32(0);
        let code = rt.run(&mut Vec::new(), None).expect("run should succeed");
        assert_eq!(code, 0, "NULL");
        assert_eq!(rt.memory().read_u32(0), before, "address 0 untouched");
    }

    #[test]
    fn alloc_remember_returns_null_and_leaves_the_list_when_the_block_does_not_fit() {
        let mut rt = remember_program(&[100, 0x7FFF_0000], None);
        rt.run(&mut Vec::new(), None).expect("run should succeed");
        let chain = remember_chain(&rt);
        assert_eq!(chain.len(), 1, "only the first allocation is on the list");
        assert_eq!(chain[0].1, 100);
    }

    #[test]
    fn end_to_end_auto_request_always_returns_true() {
        let words = [RTS];
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&jsr_disp16_a6(-348));
        full.extend_from_slice(&words);
        let mut rt = runtime_with_program(&full);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 1);
    }

    #[test]
    fn end_to_end_easy_request_args_always_returns_zero() {
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&jsr_disp16_a6(-588));
        full.push(RTS);
        let mut rt = runtime_with_program(&full);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    #[test]
    fn end_to_end_get_screen_data_copies_real_default_screen() {
        let buf_addr: u32 = 0x1_8000;
        let mut words = vec![
            move_imm_to_a(0), // A0 = buffer
            (buf_addr >> 16) as u16,
            buf_addr as u16,
            move_imm_to_d(0), // D0 = size (whole struct)
            (SCREEN_SIZE >> 16) as u16,
            SCREEN_SIZE as u16,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-426)); // GetScreenData
        words.push(RTS);
        let mut rt = intuition_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 1, "GetScreenData should return TRUE");
        let width = rt.memory().read_u16(buf_addr + SCR_WIDTH);
        let height = rt.memory().read_u16(buf_addr + SCR_HEIGHT);
        assert_eq!(width, 640);
        assert_eq!(height, 200);
    }

    /// A program that calls `GetScreenData` with `size` in `D0`, and a buffer
    /// at 0x1_8000 pre-filled with `fill`: the bytes it left.
    fn get_screen_data_filled(d0: u32, fill: u8) -> Vec<u8> {
        let buf_addr: u32 = 0x1_8000;
        let mut words = vec![
            move_imm_to_a(0),
            (buf_addr >> 16) as u16,
            buf_addr as u16,
            move_imm_to_d(0),
            (d0 >> 16) as u16,
            d0 as u16,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-426));
        words.push(RTS);
        let mut rt = intuition_program(&words);
        for i in 0..400 {
            rt.memory_mut().write_u8(buf_addr + i, fill);
        }
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        (0..400)
            .map(|i| rt.memory().read_u8(buf_addr + i))
            .collect()
    }

    /// How many bytes `GetScreenData` wrote: the last that differs from the
    /// fill, under two fills so that a byte the screen has as the fill value
    /// still shows.
    fn get_screen_data_with_d0(d0: u32) -> usize {
        [0xAA, 0x55]
            .into_iter()
            .map(|fill| {
                get_screen_data_filled(d0, fill)
                    .iter()
                    .rposition(|&b| b != fill)
                    .map_or(0, |i| i + 1)
            })
            .max()
            .unwrap()
    }

    #[test]
    fn get_screen_data_size_is_the_low_word_of_d0_as_on_real_kickstart() {
        // Real Kickstart 3.1 (40.68) and 3.2, from Copperline: the high word
        // is garbage a `move.w #n,d0` left behind, and is ignored.
        assert_eq!(get_screen_data_with_d0(20), 20);
        assert_eq!(get_screen_data_with_d0(0x0001_0014), 20);
        assert_eq!(get_screen_data_with_d0(0xFFFF_0014), 20);
        assert_eq!(get_screen_data_with_d0(0x00BE_00BE), 190);
        assert_eq!(get_screen_data_with_d0(0xFFFF_0000), 0);
    }

    #[test]
    fn get_screen_data_copies_at_most_a_346_byte_struct_screen() {
        // sizeof(struct Screen) in the NDK 3.2 headers, and what a real
        // Kickstart 3.1 and 3.2 copy for a size of 512.
        assert_eq!(SCREEN_SIZE, 346);
        assert_eq!(get_screen_data_with_d0(512), 346);
        assert_eq!(get_screen_data_with_d0(346), 346);
        assert_eq!(get_screen_data_with_d0(345), 345);
    }

    #[test]
    fn the_tail_of_struct_screen_is_at_the_ndk_offsets() {
        // From `offsetof` in the NDK 3.2 headers (m68k-amigaos-gcc 16.2):
        // Layer_Info is 102 bytes, so the fields after it start at 326.
        assert_eq!(SCR_LAYERINFO + SCR_LAYERINFO_SIZE, 326);
        assert_eq!(
            [
                SCR_FIRSTGADGET,
                SCR_DETAILPEN,
                SCR_BLOCKPEN,
                SCR_SAVECOLOR0,
                SCR_BARLAYER,
                SCR_EXTDATA,
                SCR_USERDATA
            ],
            [326, 330, 331, 332, 334, 338, 342]
        );
        assert_eq!(SCR_USERDATA + 4, SCREEN_SIZE);
    }

    // --- GetPrefs, CloseWorkBench, OpenWorkBench ---

    /// A program that calls `GetPrefs` with a buffer at 0x1_8000 filled with
    /// `fill` and `d0` as the size: the bytes after it, and what it returned.
    fn get_prefs_with_d0(d0: u32, fill: u8) -> (Vec<u8>, u32) {
        let buf_addr: u32 = 0x1_8000;
        let mut words = vec![
            move_imm_to_a(0),
            (buf_addr >> 16) as u16,
            buf_addr as u16,
            move_imm_to_d(0),
            (d0 >> 16) as u16,
            d0 as u16,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-132)); // GetPrefs
        words.push(RTS);
        let mut rt = intuition_program(&words);
        for i in 0..300 {
            rt.memory_mut().write_u8(buf_addr + i, fill);
        }
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let bytes = (0..300)
            .map(|i| rt.memory().read_u8(buf_addr + i))
            .collect();
        (bytes, code as u32)
    }

    /// How many bytes `GetPrefs` wrote, under two fills.
    fn get_prefs_len(d0: u32) -> usize {
        [0xAA, 0x55]
            .into_iter()
            .map(|fill| {
                get_prefs_with_d0(d0, fill)
                    .0
                    .iter()
                    .rposition(|&b| b != fill)
                    .map_or(0, |i| i + 1)
            })
            .max()
            .unwrap()
    }

    #[test]
    fn get_prefs_copies_the_size_given_up_to_232_bytes_and_returns_the_buffer() {
        // Kickstart 3.1 (40.68) and 3.2 in Copperline: 20 for 20, 232 for
        // 512, 0 for a size of 0 in the low word, and D0 is the buffer.
        assert_eq!(get_prefs_len(20), 20);
        assert_eq!(get_prefs_len(232), 232);
        assert_eq!(get_prefs_len(512), 232);
        assert_eq!(get_prefs_len(0), 0);
        assert_eq!(get_prefs_with_d0(20, 0xAA).1, 0x1_8000);
        // The size is the low word (as Kickstart 3.2's is; 3.1 copied 232
        // for $00010014, which would overflow a buffer of the size meant).
        assert_eq!(get_prefs_len(0x0001_0014), 20);
        assert_eq!(get_prefs_len(0xFFFF_0000), 0);
    }

    #[test]
    fn get_prefs_gives_the_defaults_of_a_freshly_booted_kickstart() {
        let (bytes, _) = get_prefs_with_d0(232, 0xAA);
        // The first fields, and the printer's name, as read on 3.1 and 3.2.
        assert_eq!(bytes[..8], [0x09, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(&bytes[128..135], b"generic");
        assert_eq!(bytes[..232], DEFAULT_PREFS[..]);
        assert_eq!(bytes[232], 0xAA, "nothing past the struct is written");
    }

    /// `move.l d0,addr.l`.
    fn store_d0(addr: u32) -> [u16; 3] {
        [0x23C0, (addr >> 16) as u16, addr as u16]
    }

    /// Runs `calls` (an LVO each, or the marker `OPEN_WINDOW`/`CLOSE_WINDOW`)
    /// and returns D0 after each, read back from 0x1_9000 on.
    const OPEN_WINDOW: i32 = -204;
    const CLOSE_WINDOW: i32 = -72;
    fn workbench_calls(calls: &[i32]) -> Vec<u32> {
        let nw_addr: u32 = 0x1_8000;
        let mut full = movea_intuition_base_to_a6().to_vec();
        for (i, &lvo) in calls.iter().enumerate() {
            if lvo == OPEN_WINDOW {
                full.extend_from_slice(&[move_imm_to_a(0), (nw_addr >> 16) as u16, nw_addr as u16]);
                full.extend_from_slice(&jsr_disp16_a6(lvo as i16 as i32));
                full.push(0x2440); // MOVEA.L D0,A2: the window, kept for CloseWindow
            } else if lvo == CLOSE_WINDOW {
                full.push(0x204A); // MOVEA.L A2,A0
                full.extend_from_slice(&jsr_disp16_a6(lvo));
            } else {
                full.extend_from_slice(&jsr_disp16_a6(lvo));
            }
            full.extend_from_slice(&store_d0(0x1_9000 + 4 * i as u32));
        }
        full.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        mem.write_u16(nw_addr + NW_WIDTH, 100);
        mem.write_u16(nw_addr + NW_HEIGHT, 50);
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
        rt.run(&mut out, None).expect("run should succeed");
        (0..calls.len() as u32)
            .map(|i| rt.memory().read_u32(0x1_9000 + 4 * i))
            .collect()
    }

    const CLOSE_WORKBENCH: i32 = -78;
    const OPEN_WORKBENCH: i32 = -210;

    #[test]
    fn close_and_open_workbench_toggle_it_as_on_real_kickstart() {
        // Kickstart 3.1 and 3.2: CloseWorkBench is TRUE when it closes the
        // screen and FALSE when it is already closed; OpenWorkBench returns
        // the screen, the same one each time, and CloseWorkBench closes it
        // again. (A boot from ROM starts with it closed; a booted system has
        // it open, so a program's first CloseWorkBench is TRUE here.)
        let got = workbench_calls(&[
            CLOSE_WORKBENCH,
            CLOSE_WORKBENCH,
            OPEN_WORKBENCH,
            OPEN_WORKBENCH,
            CLOSE_WORKBENCH,
            CLOSE_WORKBENCH,
        ]);
        assert_eq!(got[..2], [1, 0], "closes, then already closed");
        assert_ne!(got[2], 0, "OpenWorkBench returns the screen");
        assert_eq!(got[2], got[3], "the same screen each time");
        assert_eq!(got[4..], [1, 0]);
    }

    #[test]
    fn a_window_opened_on_a_closed_workbench_opens_it_again() {
        // Kickstart 3.1 and 3.2: after CloseWorkBench, an OpenWindow and its
        // CloseWindow, CloseWorkBench is TRUE again: the window reopened it.
        let got = workbench_calls(&[CLOSE_WORKBENCH, OPEN_WINDOW, CLOSE_WINDOW, CLOSE_WORKBENCH]);
        assert_eq!(got[0], 1, "closed it");
        assert_ne!(got[1], 0, "the window opened");
        assert_eq!(got[3], 1, "and it had reopened the Workbench");
    }

    #[test]
    fn a_window_open_on_the_workbench_keeps_it_from_closing() {
        // Kickstart 3.1 and 3.2: FALSE with a window open, TRUE once it is
        // closed.
        let got = workbench_calls(&[OPEN_WINDOW, CLOSE_WORKBENCH, CLOSE_WINDOW, CLOSE_WORKBENCH]);
        assert_ne!(got[0], 0, "the window opened");
        assert_eq!(got[1], 0, "FALSE with a window open");
        assert_eq!(got[3], 1, "TRUE after it is closed");
    }

    #[test]
    fn end_to_end_lock_pub_screen_default_returns_real_screen() {
        let words = [
            move_imm_to_a(0), // A0 = NULL name -> default public screen
            0,
            0,
        ];
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        full.extend_from_slice(&jsr_disp16_a6(-510)); // LockPubScreen
        full.push(RTS);
        let mut rt = runtime_with_program(&full);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "LockPubScreen(NULL) should return a real Screen*");
        let width = rt.memory().read_u16(code as u32 + SCR_WIDTH);
        assert_eq!(width, 640);
    }

    #[test]
    fn end_to_end_lock_pub_screen_unknown_name_fails() {
        let name_addr: u32 = 0x1_8000;
        let words = [move_imm_to_a(0), (name_addr >> 16) as u16, name_addr as u16];
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        full.extend_from_slice(&jsr_disp16_a6(-510)); // LockPubScreen
        full.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, name_addr, b"NoSuchScreen");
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
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    #[test]
    fn end_to_end_open_close_window_round_trip() {
        let nw_addr: u32 = 0x1_8000;
        let words = vec![
            move_imm_to_a(0), // A0 = &NewWindow
            (nw_addr >> 16) as u16,
            nw_addr as u16,
        ];
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        full.extend_from_slice(&jsr_disp16_a6(-204)); // OpenWindow -> D0
        // A0 = D0 (the returned Window*), then CloseWindow(A0).
        full.push(0x2040); // MOVEA.L D0,A0
        full.extend_from_slice(&jsr_disp16_a6(-72)); // CloseWindow
        full.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        mem.write_u16(nw_addr + NW_WIDTH, 100);
        mem.write_u16(nw_addr + NW_HEIGHT, 50);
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
        let mut out = Vec::new();
        // CloseWindow returns void (D0 is left holding OpenWindow's
        // stale Window* -- not asserted here); what this test actually
        // exercises is that freeing the Window/RastPort/UserPort
        // succeeds without CloseWindow's own double/invalid-free
        // HandlerFailed check tripping.
        rt.run(&mut out, None).expect("run should succeed");
    }

    #[test]
    fn end_to_end_open_window_wires_real_screen_and_rastport() {
        let nw_addr: u32 = 0x1_8000;
        let words = [
            move_imm_to_a(0), // A0 = &NewWindow
            (nw_addr >> 16) as u16,
            nw_addr as u16,
        ];
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        full.extend_from_slice(&jsr_disp16_a6(-204)); // OpenWindow -> D0
        full.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        mem.write_u16(nw_addr + NW_WIDTH, 100);
        mem.write_u16(nw_addr + NW_HEIGHT, 50);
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
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let window = code as u32;
        assert_ne!(window, 0, "OpenWindow should return a real Window*");
        let wscreen = rt.memory().read_u32(window + WIN_WSCREEN);
        assert_ne!(wscreen, 0);
        assert_eq!(rt.memory().read_u16(wscreen + SCR_WIDTH), 640);
        let rport = rt.memory().read_u32(window + WIN_RPORT);
        assert_ne!(rport, 0);
        assert_eq!(
            rt.memory().read_u32(rport + RP_BITMAP),
            wscreen + SCR_BITMAP
        );
        let user_port = rt.memory().read_u32(window + WIN_USERPORT);
        assert_ne!(user_port, 0);
        assert_eq!(rt.memory().read_u16(window + WIN_WIDTH), 100);
        assert_eq!(rt.memory().read_u16(window + WIN_HEIGHT), 50);
    }

    #[test]
    fn end_to_end_open_window_rejects_a_stray_screen_pointer() {
        // Code review finding: NewWindow.Screen used to be trusted
        // blindly whenever non-zero. This runtime only ever has the
        // one real default screen (see open_window_handler's own
        // doc), so a non-zero value that isn't that exact address is
        // necessarily a stray/uninitialized guest pointer, not a
        // second real screen -- OpenWindow must fail cleanly (D0 = 0),
        // not compute RastPort.BitMap from garbage.
        let nw_addr: u32 = 0x1_8000;
        let words = [
            move_imm_to_a(0), // A0 = &NewWindow
            (nw_addr >> 16) as u16,
            nw_addr as u16,
        ];
        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);
        full.extend_from_slice(&jsr_disp16_a6(-204)); // OpenWindow -> D0
        full.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        mem.write_u16(nw_addr + NW_WIDTH, 100);
        mem.write_u16(nw_addr + NW_HEIGHT, 50);
        // A plausible-looking but entirely stray guest address -- not
        // the real default screen, not NULL.
        mem.write_u32(nw_addr + NW_SCREEN, 0xDEAD_BEEF);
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
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, 0,
            "OpenWindow must reject a Screen pointer that isn't the real default screen"
        );
    }

    #[test]
    fn end_to_end_current_time_writes_plausible_values() {
        let secs_addr: u32 = 0x1_8000;
        let micro_addr: u32 = 0x1_8004;

        let mut words = vec![
            move_imm_to_a(0), // A0 = &seconds
            (secs_addr >> 16) as u16,
            secs_addr as u16,
            move_imm_to_a(1), // A1 = &micros
            (micro_addr >> 16) as u16,
            micro_addr as u16,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-84)); // CurrentTime
        words.push(RTS);

        let mut rt = intuition_program(&words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");

        // Any real Amiga-epoch (1978-01-01) timestamp for "now" is a
        // large positive number of seconds; micros must be < 1_000_000.
        let secs = rt.memory().read_u32(secs_addr);
        let micro = rt.memory().read_u32(micro_addr);
        assert!(secs > 0);
        assert!(micro < 1_000_000);
    }

    #[test]
    fn end_to_end_display_alert_recoverable_returns_true() {
        let msg_addr: u32 = 0x1_8000;

        let mut words = vec![
            move_imm_to_d(0), // D0 = 0x00010000 (AG_NoMemory, AT_Recovery)
            0x0001,
            0x0000,
            move_imm_to_a(0), // A0 = message string
            (msg_addr >> 16) as u16,
            msg_addr as u16,
            move_imm_to_d(1), // D1 = height (ignored)
            0,
            0,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-90)); // DisplayAlert
        words.push(RTS);

        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, msg_addr, b"out of memory");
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
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 1);
    }

    #[test]
    fn end_to_end_display_alert_dead_end_fails_loudly() {
        let msg_addr: u32 = 0x1_8000;

        let mut words = vec![
            move_imm_to_d(0), // D0 = 0x80010000 (AG_NoMemory, AT_DeadEnd)
            0x8001,
            0x0000,
            move_imm_to_a(0), // A0 = message string
            (msg_addr >> 16) as u16,
            msg_addr as u16,
            move_imm_to_d(1), // D1 = height (ignored)
            0,
            0,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-90)); // DisplayAlert
        words.push(RTS);

        let mut full = movea_intuition_base_to_a6().to_vec();
        full.extend_from_slice(&words);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        crate::guestmem::write_c_string(&mut mem, msg_addr, b"fatal");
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
        let mut out = Vec::new();
        let err = rt
            .run(&mut out, None)
            .expect_err("dead-end DisplayAlert should fail");
        match err {
            crate::dispatch::RuntimeError::Dispatch(DispatchError::HandlerFailed {
                library,
                lvo,
                handler_name,
                ..
            }) => {
                assert_eq!(library, "intuition.library");
                assert_eq!(lvo, -90);
                assert_eq!(handler_name, "DisplayAlert");
            }
            other => panic!("expected HandlerFailed, got {other:?}"),
        }
    }
}
