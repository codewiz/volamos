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
const VP_COLORMAP: u32 = 4;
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

/// Host-side state: the lazily allocated default screen address.
pub struct IntuitionState {
    default_screen: Option<u32>,
}

impl IntuitionState {
    pub fn new() -> Self {
        Self {
            default_screen: None,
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

    // ViewPort: no real ColorMap/copper lists, but honest dimensions.
    let vp = screen + SCR_VIEWPORT;
    mem.write_u32(vp + VP_NEXT, 0);
    mem.write_u32(vp + VP_COLORMAP, 0);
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
