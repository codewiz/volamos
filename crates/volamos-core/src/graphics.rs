//! `graphics.library`, headless: fonts, a `RastPort`'s drawing state, the
//! palette (`LoadRGB4`, `GetRGB4`, over the `ColorMap` the default screen
//! gets from [`alloc_default_colormap`], called from `crate::intuition`
//! where the screen is made) and the beam (`VBeamPos`). The fonts:
//! `OpenFont`/`CloseFont`/`SetFont` handle only
//! the one font this runtime can honestly claim to know everything
//! about -- the built-in ROM font `"topaz.font"` at 8pt ("topaz 8").
//! (`SetFont` itself is font-agnostic -- a pure RastPort field update,
//! see [`set_font_handler`] -- but the only font `OpenFont` will ever
//! hand a guest here is topaz 8.) Every other `graphics.library`
//! function (rendering, blitting, custom screens,
//! any other font/size) stays unregistered/unhandled: this runtime
//! never draws anything (see `crate::intuition`'s module docs for the
//! default-screen/window model this shares a `RastPort`/`BitMap` shape
//! with), and loading a real disk-based `.font` file would mean
//! actually parsing bitmap font data this runtime has no use for.
//!
//! # Why topaz 8 specifically
//!
//! Unlike a screen's pixel geometry (plausible-looking but unverifiable
//! without real hardware to render on), topaz 8's metrics are a fixed,
//! well-documented historical fact: it's the 8x8 fixed-pitch ROM font
//! every real Kickstart ships, used for the default Workbench/Shell
//! font since the earliest AmigaOS releases. A guest program that calls
//! `OpenFont({ta_Name: "topaz.font", ta_YSize: 8, ...})` -- extremely
//! common, since it's what `GfxBase->DefaultFont` already is on a real
//! machine -- gets back a real `struct TextFont` with genuinely correct
//! `tf_XSize`/`tf_Baseline`/`tf_BoldSmear`/`tf_LoChar`/`tf_HiChar`
//! metrics, useful for any layout math (`TextLength`-style character
//! counting a caller does itself) even though this runtime implements
//! neither `TextLength` nor real rendering. `tf_CharData` (the actual
//! glyph bitmap pointer) is left `NULL` -- there is no pixel data
//! behind it, matching the default screen's `BitMap.Planes[]` staying
//! all-`NULL` for the identical reason.
//!
//! Any other font name, or any `ta_YSize` other than `8`, fails with
//! `NULL` -- the same outcome a real machine gives when the requested
//! disk font genuinely isn't installed, not a fake success.
//!
//! Struct layouts (`TA_*`/`TF_*` byte-offset consts below) are
//! hand-computed from `<graphics/text.h>` (`struct TextAttr`, `struct
//! TextFont`) plus `<exec/ports.h>`/`<exec/nodes.h>` (`struct Message`/
//! `struct Node`, `tf_Message`'s embedded type) using m68k's word (not
//! long) struct alignment -- same provenance discipline as
//! `crate::intuition`'s `SCR_*`/`WIN_*` consts.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, HandlerContext, LibraryTable};
use crate::execlist::{LN_NAME, LN_PRED, LN_PRI, LN_SUCC, LN_TYPE};
use crate::guestmem::{GuestHeap, read_c_string};
use crate::lvos::graphics::GRAPHICS_LVOS;
use crate::memory::AddressSpace;

// ---- struct TextAttr (graphics/text.h), OpenFont's input --------------

const TA_NAME: u32 = 0;
const TA_YSIZE: u32 = 4;
/// `ta_Style`/`ta_Flags` -- not read by [`open_font_handler`] (topaz 8
/// has exactly one style/flags combination this runtime honors
/// regardless of what the caller requests), only used by this module's
/// own tests to build a realistic `TextAttr`.
#[cfg(test)]
const TA_STYLE: u32 = 6;
#[cfg(test)]
const TA_FLAGS: u32 = 7;

// ---- struct TextFont (graphics/text.h), OpenFont's output -------------

/// `sizeof(struct TextFont)`.
const TEXTFONT_SIZE: u32 = 52;
/// Byte offset of the embedded `struct Message` (`tf_Message`) within
/// `struct TextFont`.
const TF_MESSAGE: u32 = 0;
const TF_YSIZE: u32 = 20;
const TF_STYLE: u32 = 22;
const TF_FLAGS: u32 = 23;
const TF_XSIZE: u32 = 24;
const TF_BASELINE: u32 = 26;
const TF_BOLDSMEAR: u32 = 28;
const TF_ACCESSORS: u32 = 30;
const TF_LOCHAR: u32 = 32;
const TF_HICHAR: u32 = 33;
const TF_CHARDATA: u32 = 34;
const TF_MODULO: u32 = 38;
const TF_CHARLOC: u32 = 40;
const TF_CHARSPACE: u32 = 44;
const TF_CHARKERN: u32 = 48;

// ---- struct RastPort (graphics/rastport.h), SetFont's target ----------
//
// Only the text-attribute fields SetFont touches -- the RastPort
// itself is allocated elsewhere (the guest's own, or
// `crate::intuition::open_window_handler`'s).

const RP_FGPEN: u32 = 25;
const RP_BGPEN: u32 = 26;
const RP_DRAWMODE: u32 = 28;
const RP_CP_X: u32 = 36;
const RP_CP_Y: u32 = 38;
const RP_FONT: u32 = 52;
const RP_ALGOSTYLE: u32 = 56;
const RP_TXFLAGS: u32 = 57;
const RP_TXHEIGHT: u32 = 58;
const RP_TXWIDTH: u32 = 60;
const RP_TXBASELINE: u32 = 62;
const RP_TXSPACING: u32 = 64;

// ---- struct Message (exec/ports.h), embedded as tf_Message ------------

const MN_NODE: u32 = 0;
const MN_REPLYPORT: u32 = 14;
const MN_LENGTH: u32 = 18;

/// `exec/nodes.h`'s `NT_FONT` (12) -- a font's `tf_Message.mn_Node.
/// ln_Type` on the real graphics.library font list. This runtime never
/// actually links the font onto any list (there is no font list here),
/// but a caller reading the node type back sees the real value.
const NT_FONT: u8 = 12;

/// `FS_NORMAL` (0), per `<graphics/text.h>` -- topaz 8's intrinsic
/// style.
const FS_NORMAL: u8 = 0;
/// `FPF_ROMFONT | FPF_DESIGNED` (`0x01 | 0x40`), per `<graphics/
/// text.h>` -- topaz 8 is a built-in ROM font with an explicitly
/// designed (not constructed) size.
const TOPAZ_FLAGS: u8 = 0x41;

/// `"topaz.font"`, the only font name [`open_font_handler`] honors.
const TOPAZ_NAME: &[u8] = b"topaz.font";
/// The only `ta_YSize` [`open_font_handler`] honors -- see the module
/// docs for why this runtime can't honestly claim any other size.
const TOPAZ_YSIZE: u16 = 8;
const TOPAZ_XSIZE: u16 = 8;
const TOPAZ_BASELINE: u16 = 6;
const TOPAZ_BOLDSMEAR: u16 = 1;
const TOPAZ_LOCHAR: u8 = 0;
const TOPAZ_HICHAR: u8 = 255;

/// `OpenFont` (`A0` = `const struct TextAttr*`). Succeeds only for
/// `ta_Name == "topaz.font"` and `ta_YSize == 8` -- see the module
/// docs. `D0` = a real `struct TextFont*` with genuine topaz-8 metrics
/// (no glyph bitmap data behind `tf_CharData`), or `0` for any other
/// request, matching real `OpenFont`'s own "font not found" return.
fn open_font_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let text_attr = ctx.cpu.address_register(AddressRegister(0));
    let name_ptr = ctx.mem.read_u32(text_attr + TA_NAME);
    let y_size = ctx.mem.read_u16(text_attr + TA_YSIZE);
    let name = read_c_string(ctx.mem, name_ptr);

    if name != TOPAZ_NAME || y_size != TOPAZ_YSIZE {
        ctx.cpu.set_data_register(crate::cpu::DataRegister(0), 0);
        return Ok(());
    }

    let Ok(font) = ctx.heap.alloc(&mut *ctx.mem, TEXTFONT_SIZE) else {
        ctx.cpu.set_data_register(crate::cpu::DataRegister(0), 0);
        return Ok(());
    };
    let name_addr = match alloc_font_name(ctx.heap, ctx.mem) {
        Some(addr) => addr,
        None => {
            ctx.heap
                .free(font)
                .expect("just-allocated TextFont is live");
            ctx.cpu.set_data_register(crate::cpu::DataRegister(0), 0);
            return Ok(());
        }
    };

    let msg = font + TF_MESSAGE;
    ctx.mem.write_u32(msg + MN_NODE + LN_SUCC, 0);
    ctx.mem.write_u32(msg + MN_NODE + LN_PRED, 0);
    ctx.mem.write_u8(msg + MN_NODE + LN_TYPE, NT_FONT);
    ctx.mem.write_u8(msg + MN_NODE + LN_PRI, 0);
    ctx.mem.write_u32(msg + MN_NODE + LN_NAME, name_addr);
    ctx.mem.write_u32(msg + MN_REPLYPORT, 0);
    ctx.mem.write_u16(msg + MN_LENGTH, TEXTFONT_SIZE as u16);

    ctx.mem.write_u16(font + TF_YSIZE, TOPAZ_YSIZE);
    ctx.mem.write_u8(font + TF_STYLE, FS_NORMAL);
    ctx.mem.write_u8(font + TF_FLAGS, TOPAZ_FLAGS);
    ctx.mem.write_u16(font + TF_XSIZE, TOPAZ_XSIZE);
    ctx.mem.write_u16(font + TF_BASELINE, TOPAZ_BASELINE);
    ctx.mem.write_u16(font + TF_BOLDSMEAR, TOPAZ_BOLDSMEAR);
    ctx.mem.write_u16(font + TF_ACCESSORS, 0);
    ctx.mem.write_u8(font + TF_LOCHAR, TOPAZ_LOCHAR);
    ctx.mem.write_u8(font + TF_HICHAR, TOPAZ_HICHAR);
    ctx.mem.write_u32(font + TF_CHARDATA, 0);
    ctx.mem.write_u16(font + TF_MODULO, 0);
    ctx.mem.write_u32(font + TF_CHARLOC, 0);
    ctx.mem.write_u32(font + TF_CHARSPACE, 0);
    ctx.mem.write_u32(font + TF_CHARKERN, 0);

    ctx.cpu.set_data_register(crate::cpu::DataRegister(0), font);
    Ok(())
}

/// Allocates and writes the `"topaz.font"` name string used as both
/// `tf_Message.mn_Node.ln_Name` and (per real `OpenFont` convention)
/// the font's own identity -- a fresh copy per `OpenFont` call, freed
/// by [`close_font_handler`] alongside the rest.
fn alloc_font_name<M: AddressSpace>(heap: &mut GuestHeap, mem: &mut M) -> Option<u32> {
    let addr = heap.alloc(&mut *mem, TOPAZ_NAME.len() as u32 + 1).ok()?;
    crate::guestmem::write_c_string(mem, addr, TOPAZ_NAME);
    Some(addr)
}

/// `CloseFont` (`A1` = `struct TextFont*`). Frees the `TextFont` and
/// its name string allocated by [`open_font_handler`]. `NULL` is a
/// legal no-op, matching this runtime's other `Close*` handlers'
/// convention.
fn close_font_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let font = ctx.cpu.address_register(AddressRegister(1));
    if font == 0 {
        return Ok(());
    }
    let name_addr = ctx.mem.read_u32(font + TF_MESSAGE + MN_NODE + LN_NAME);
    let fail =
        |what: &str, addr: u32, e: crate::guestmem::GuestHeapError| DispatchError::HandlerFailed {
            library: "graphics.library".to_string(),
            lvo: -78,
            handler_name: "CloseFont".to_string(),
            message: format!("CloseFont({font:#010x}): freeing {what} at {addr:#010x}: {e}"),
        };
    if name_addr != 0 {
        ctx.heap
            .free(name_addr)
            .map_err(|e| fail("font name", name_addr, e))?;
    }
    ctx.heap.free(font).map_err(|e| fail("TextFont", font, e))?;
    Ok(())
}

/// `SetFont` (`A1` = `struct RastPort*`, `A0` = `struct TextFont*`).
/// Stores the font in `rp_Font` and copies its metrics into the
/// RastPort's text attributes (`TxHeight`/`TxWidth`/`TxBaseline` from
/// `tf_YSize`/`tf_XSize`/`tf_Baseline`, `TxSpacing` = 0), clearing any
/// previous soft style (`AlgoStyle`/`TxFlags` = 0) -- exactly the
/// real function's documented effect ("sets the font in the RastPort
/// ... and updates the text attributes to reflect that change. This
/// function clears the effect of any previous soft styles", per the
/// Autodoc). No return value. A pure struct-field update -- nothing to
/// render, so nothing here is faked. A `NULL` font is a no-op (the
/// Autodoc explicitly discourages `SetFont(rp, 0)` and documents it as
/// broken on real releases; failing quietly beats emulating "spurious
/// low memory accesses").
fn set_font_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let font = ctx.cpu.address_register(AddressRegister(0));
    if font == 0 {
        return Ok(());
    }
    let y_size = ctx.mem.read_u16(font + TF_YSIZE);
    let x_size = ctx.mem.read_u16(font + TF_XSIZE);
    let baseline = ctx.mem.read_u16(font + TF_BASELINE);
    ctx.mem.write_u32(rp + RP_FONT, font);
    ctx.mem.write_u8(rp + RP_ALGOSTYLE, 0);
    ctx.mem.write_u8(rp + RP_TXFLAGS, 0);
    ctx.mem.write_u16(rp + RP_TXHEIGHT, y_size);
    ctx.mem.write_u16(rp + RP_TXWIDTH, x_size);
    ctx.mem.write_u16(rp + RP_TXBASELINE, baseline);
    ctx.mem.write_u16(rp + RP_TXSPACING, 0);
    Ok(())
}

// ---- Rendering state setters + pretend-succeed render calls -----------
//
// The state setters (`SetAPen`/`SetBPen`/`SetDrMd`/`Move`) store their
// values honestly into the caller's RastPort -- pure field updates a
// guest can read back consistently, exactly what the real functions do
// minus the hardware side effects. The render calls (`Draw`/`Text`/
// `RectFill`/`SetRast`) pretend to succeed without drawing anything --
// there are no pixels here to draw into (`BitMap.Planes[]` is
// all-`NULL`, see `crate::intuition`) -- but still perform their
// documented *state* side effects (`Draw`/`Text` advance the pen
// position) so a guest doing incremental layout math stays consistent.
// `Text`'s advance and `TextLength`'s return are genuinely correct, not
// pretend, for this runtime's fixed-width topaz 8: width is exactly
// `count * (TxWidth + TxSpacing)`. `WaitTOF`/`WaitBlit` return
// immediately -- with no display beam or blitter, "done" is the honest
// answer.

/// `SetAPen` (`A1` = rp, `D0` = pen). Stores `FgPen`.
fn set_a_pen_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let pen = ctx.cpu.data_register(crate::cpu::DataRegister(0));
    ctx.mem.write_u8(rp + RP_FGPEN, pen as u8);
    Ok(())
}

/// `SetBPen` (`A1` = rp, `D0` = pen). Stores `BgPen`.
fn set_b_pen_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let pen = ctx.cpu.data_register(crate::cpu::DataRegister(0));
    ctx.mem.write_u8(rp + RP_BGPEN, pen as u8);
    Ok(())
}

/// `SetDrMd` (`A1` = rp, `D0` = drawing mode). Stores `DrawMode`.
fn set_dr_md_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let mode = ctx.cpu.data_register(crate::cpu::DataRegister(0));
    ctx.mem.write_u8(rp + RP_DRAWMODE, mode as u8);
    Ok(())
}

/// `Move` (`A1` = rp, `D0` = x, `D1` = y). Stores the pen position
/// (`cp_x`/`cp_y`) -- the real function's entire effect.
fn move_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let x = ctx.cpu.data_register(crate::cpu::DataRegister(0));
    let y = ctx.cpu.data_register(crate::cpu::DataRegister(1));
    ctx.mem.write_u16(rp + RP_CP_X, x as u16);
    ctx.mem.write_u16(rp + RP_CP_Y, y as u16);
    Ok(())
}

/// `Draw` (`A1` = rp, `D0` = x, `D1` = y). No line is drawn (nothing
/// to draw into); the pen position still moves to the endpoint, real
/// `Draw`'s documented state side effect.
fn draw_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    move_handler(ctx)
}

/// `Text` (`A1` = rp, `A0` = string, `D0` = count). Nothing is
/// rendered; the pen position still advances by the text's width --
/// genuinely correct for fixed-width topaz 8: `count * (TxWidth +
/// TxSpacing)`. `D0` = `0` (the classic return).
fn text_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let count = ctx.cpu.data_register(crate::cpu::DataRegister(0)) & 0xFFFF;
    let advance = text_pixel_width(ctx.mem, rp, count);
    let cp_x = ctx.mem.read_u16(rp + RP_CP_X);
    ctx.mem
        .write_u16(rp + RP_CP_X, cp_x.wrapping_add(advance as u16));
    ctx.cpu.set_data_register(crate::cpu::DataRegister(0), 0);
    Ok(())
}

/// `TextLength` (`A1` = rp, `A0` = string, `D0` = count). `D0` = the
/// text's pixel width -- genuinely correct for a fixed-width font, see
/// [`text_handler`].
fn text_length_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let rp = ctx.cpu.address_register(AddressRegister(1));
    let count = ctx.cpu.data_register(crate::cpu::DataRegister(0)) & 0xFFFF;
    let width = text_pixel_width(ctx.mem, rp, count);
    ctx.cpu
        .set_data_register(crate::cpu::DataRegister(0), width);
    Ok(())
}

/// `count * (TxWidth + TxSpacing)` off the RastPort's current text
/// attributes -- exact for any fixed-width font (the only kind
/// [`open_font_handler`] hands out).
fn text_pixel_width<M: AddressSpace>(mem: &M, rp: u32, count: u32) -> u32 {
    let tx_width = mem.read_u16(rp + RP_TXWIDTH) as u32;
    let tx_spacing = mem.read_u16(rp + RP_TXSPACING) as i16 as i32;
    count.wrapping_mul((tx_width as i32 + tx_spacing).max(0) as u32)
}

/// `RectFill` (`A1` = rp, `D0`-`D3` = corners). Pretends to succeed;
/// nothing to fill. No state side effects (real `RectFill` doesn't
/// move the pen).
fn rect_fill_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// `SetRast` (`A1` = rp, `D0` = pen). Pretends to succeed; nothing to
/// clear.
fn set_rast_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

// ---- struct ColorMap (graphics/view.h), what a ViewPort's colours are in ----

/// Byte offsets of `struct ColorMap`'s `Flags` (UBYTE), `Type` (UBYTE),
/// `Count` (UWORD) and `ColorTable` (UWORD pointer): `m68k-amigaos-gcc`'s
/// `offsetof` on the NDK 3.2 headers gives 0, 1, 2 and 4, and a size of 52.
pub(crate) const CM_TYPE: u32 = 1;
pub(crate) const CM_COUNT: u32 = 2;
pub(crate) const CM_COLORTABLE: u32 = 4;
pub(crate) const COLORMAP_SIZE: u32 = 52;
/// `COLORMAP_TYPE_V39`, the `Type` of the default screen's map.
pub(crate) const COLORMAP_TYPE_V39: u8 = 2;

/// The colours a real Kickstart 3.1 (40.68) and 3.2 give the Workbench
/// screen's `ColorMap` (32 entries, `Count` 32), read back with `GetRGB4`
/// in Copperline: the same on both.
pub(crate) const DEFAULT_COLORS: [u16; 32] = [
    0x0AAA, 0x0000, 0x0FFF, 0x068B, 0x000F, 0x0F0F, 0x00FF, 0x0FFF, 0x0620, 0x0E50, 0x09F1, 0x0EB0,
    0x055F, 0x092F, 0x00F8, 0x0CCC, 0x0000, 0x0E44, 0x0000, 0x0EEC, 0x0444, 0x0555, 0x0666, 0x0777,
    0x0888, 0x0999, 0x0AAA, 0x0BBB, 0x0CCC, 0x0DDD, 0x0EEE, 0x0FFF,
];

/// Allocates the `ColorMap` of the default screen's `ViewPort`, with
/// [`DEFAULT_COLORS`] in a table of its own, and returns it. Zeroed otherwise
/// (`Flags`, the transparency fields). Called when the screen is made, from
/// `crate::intuition`; panics if the guest heap has no room for 116 bytes,
/// as the screen's other allocations do.
pub(crate) fn alloc_default_colormap(heap: &mut GuestHeap, mem: &mut dyn AddressSpace) -> u32 {
    let colormap = heap
        .alloc(&mut *mem, COLORMAP_SIZE)
        .expect("guest heap has room for the Screen's ColorMap");
    let table = heap
        .alloc(&mut *mem, 2 * DEFAULT_COLORS.len() as u32)
        .expect("guest heap has room for the ColorMap's colour table");
    for off in (0..COLORMAP_SIZE).step_by(4) {
        mem.write_u32(colormap + off, 0);
    }
    mem.write_u8(colormap + CM_TYPE, COLORMAP_TYPE_V39);
    mem.write_u16(colormap + CM_COUNT, DEFAULT_COLORS.len() as u16);
    mem.write_u32(colormap + CM_COLORTABLE, table);
    for (i, color) in DEFAULT_COLORS.iter().enumerate() {
        mem.write_u16(table + 2 * i as u32, *color);
    }
    colormap
}

/// The colour table of the `ColorMap` at `cm`, as `(table, count)`, if there
/// is one.
fn color_table(mem: &dyn AddressSpace, cm: u32) -> Option<(u32, u32)> {
    if cm == 0 {
        return None;
    }
    let table = mem.read_u32(cm + CM_COLORTABLE);
    let count = u32::from(mem.read_u16(cm + CM_COUNT));
    (table != 0).then_some((table, count))
}

/// `LoadRGB4` (`A0` = `ViewPort`, `A1` = a table of `UWORD` colours as
/// `$0RGB`, `D0` = how many): sets that many entries of the `ViewPort`'s
/// `ColorMap`, from the first, and returns nothing. Nothing is shown here, so
/// the map is all there is to set.
///
/// Measured against `GetRGB4` on Kickstart 3.1 (40.68) and 3.2 in
/// Copperline: `LoadRGB4(vp, {$0F00, $00F0}, 2)` made entry 0 `$F00` and
/// entry 1 `$0F0`, and a count of 0 changed nothing. Not measured, and
/// guarded here so that a guest's mistake is not a host's: a count above the
/// map's `Count` stops at it, a `ViewPort` that is `NULL` or has no map does
/// nothing (a real one would likely fault), and the low 12 bits of an entry
/// are kept, as the map holds 4 bits a gun.
fn load_rgb4_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let viewport = ctx.cpu.address_register(AddressRegister(0));
    let colors = ctx.cpu.address_register(AddressRegister(1));
    let count = ctx.cpu.data_register(DataRegister(0)) & 0xFFFF;
    if viewport == 0 {
        return Ok(());
    }
    let cm = ctx.mem.read_u32(viewport + crate::intuition::VP_COLORMAP);
    let Some((table, map_count)) = color_table(&*ctx.mem, cm) else {
        return Ok(());
    };
    for i in 0..count.min(map_count) {
        let color = ctx.mem.read_u16(colors + 2 * i) & 0x0FFF;
        ctx.mem.write_u16(table + 2 * i, color);
    }
    Ok(())
}

/// `GetRGB4` (`A0` = `ColorMap`, `D0` = entry): the entry's `$0RGB`, or `-1`
/// for one the map doesn't have (Kickstart 3.1 and 3.2 give `-1` for entry
/// `Count` and for 999).
fn get_rgb4_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let cm = ctx.cpu.address_register(AddressRegister(0));
    let entry = ctx.cpu.data_register(DataRegister(0));
    let color = match color_table(&*ctx.mem, cm) {
        Some((table, count)) if entry < count => u32::from(ctx.mem.read_u16(table + 2 * entry)),
        _ => u32::MAX,
    };
    ctx.cpu.set_data_register(DataRegister(0), color);
    Ok(())
}

/// Lines in a PAL frame, 0 to 312 on a real Kickstart 3.1 and 3.2 (the range
/// `VBeamPos` took over 20 000 calls in Copperline, changing as the beam
/// moved).
const FRAME_LINES: u128 = 313;
/// A scan line is 64 microseconds.
const LINE_MICROS: u128 = 64;

/// The scan line a counter of E-clock `ticks` is at: 64 microseconds to a
/// line, wrapping every 313.
fn beam_line(ticks: u64) -> u32 {
    let micros = u128::from(ticks) * 1_000_000 / u128::from(crate::exectask::ECLOCK_PAL_HZ);
    ((micros / LINE_MICROS) % FRAME_LINES) as u32
}

/// `VBeamPos` (no args): the vertical position of the video beam, as a line
/// number. There is no beam here, so it is where one would be: the line the
/// time is at (see [`beam_line`]), from the emulated time under `--clock-mhz`
/// (the same E-clock `ReadEClock` reads, which advances as the program's
/// instructions do, so a loop waiting for the line to change ends, and a run
/// is repeatable) and from the host's monotonic clock without. Door games seed
/// their random numbers with it.
fn vbeam_pos_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let line = beam_line(crate::exectask::eclock_ticks_now(&*ctx.cpu));
    ctx.cpu.set_data_register(DataRegister(0), line);
    Ok(())
}

/// `WaitTOF` (no args). Returns immediately -- no display beam to wait
/// on.
fn wait_tof_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// `WaitBlit` (no args). Returns immediately -- no blitter.
fn wait_blit_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// Registers this module's `graphics.library` handlers, looked up by
/// name through [`GRAPHICS_LVOS`], following
/// [`crate::intuition::register_intuition_handlers`]'s registration
/// pattern. Called unconditionally from [`crate::dispatch::Runtime::
/// new`] -- `graphics.library` is a
/// [`crate::dispatch::STANDARD_WORKBENCH_LIBRARIES`] member (always
/// present, matching real KS/WB 3.1 ROM-resident behavior).
pub fn register_graphics_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    crate::dispatch::GRAPHICS_LIBRARY_BASE,
                    GRAPHICS_LVOS,
                    "graphics.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in GRAPHICS_LVOS: {e}", $name));
        };
    }
    reg!("OpenFont", open_font_handler::<C>);
    reg!("CloseFont", close_font_handler::<C>);
    reg!("SetFont", set_font_handler::<C>);
    reg!("SetAPen", set_a_pen_handler::<C>);
    reg!("SetBPen", set_b_pen_handler::<C>);
    reg!("SetDrMd", set_dr_md_handler::<C>);
    reg!("Move", move_handler::<C>);
    reg!("Draw", draw_handler::<C>);
    reg!("Text", text_handler::<C>);
    reg!("TextLength", text_length_handler::<C>);
    reg!("RectFill", rect_fill_handler::<C>);
    reg!("SetRast", set_rast_handler::<C>);
    reg!("LoadRGB4", load_rgb4_handler::<C>);
    reg!("GetRGB4", get_rgb4_handler::<C>);
    reg!("VBeamPos", vbeam_pos_handler::<C>);
    reg!("WaitTOF", wait_tof_handler::<C>);
    reg!("WaitBlit", wait_blit_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{GRAPHICS_LIBRARY_BASE, Runtime, StartConfig};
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
    fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
        [0x4EAE, disp as u16]
    }
    const RTS: u16 = 0x4E75;

    fn movea_graphics_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (GRAPHICS_LIBRARY_BASE >> 16) as u16,
            GRAPHICS_LIBRARY_BASE as u16,
        ]
    }

    fn runtime_with_program_and_text_attr(
        name: &[u8],
        y_size: u16,
        words: &[u16],
    ) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        let mut full = movea_graphics_base_to_a6().to_vec();
        full.extend_from_slice(words);
        load_words(&mut mem, entry, &full);

        let name_addr: u32 = 0x1_8000;
        let ta_addr: u32 = 0x1_8100;
        crate::guestmem::write_c_string(&mut mem, name_addr, name);
        mem.write_u32(ta_addr + TA_NAME, name_addr);
        mem.write_u16(ta_addr + TA_YSIZE, y_size);
        mem.write_u8(ta_addr + TA_STYLE, 0);
        mem.write_u8(ta_addr + TA_FLAGS, 0);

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

    #[test]
    fn end_to_end_open_font_topaz_8_returns_real_metrics() {
        let ta_addr: u32 = 0x1_8100;
        let mut words = vec![
            move_imm_to_a(0), // A0 = &TextAttr
            (ta_addr >> 16) as u16,
            ta_addr as u16,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-72)); // OpenFont
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 8, &words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let font = code as u32;
        assert_ne!(font, 0, "OpenFont(topaz.font, 8) should succeed");
        assert_eq!(rt.memory().read_u16(font + TF_YSIZE), 8);
        assert_eq!(rt.memory().read_u16(font + TF_XSIZE), 8);
        assert_eq!(rt.memory().read_u16(font + TF_BASELINE), 6);
        assert_eq!(rt.memory().read_u16(font + TF_BOLDSMEAR), 1);
        assert_eq!(rt.memory().read_u8(font + TF_LOCHAR), 0);
        assert_eq!(rt.memory().read_u8(font + TF_HICHAR), 255);
    }

    // --- LoadRGB4, GetRGB4, VBeamPos ---

    /// A program that locks the default public screen (keeping it in A2),
    /// then runs `body` with A6 = graphics.library; returns D0 at the end.
    /// Colour words to load are at 0x1_8000.
    fn screen_program(body: &[u16], colors: &[u16]) -> i32 {
        use crate::dispatch::INTUITION_LIBRARY_BASE;
        let mut full = vec![
            move_imm_to_a(6),
            (INTUITION_LIBRARY_BASE >> 16) as u16,
            INTUITION_LIBRARY_BASE as u16,
            move_imm_to_a(0), // A0 = NULL: the default public screen
            0,
            0,
        ];
        full.extend_from_slice(&jsr_disp16_a6(-510)); // LockPubScreen
        full.push(0x2440); // movea.l d0,a2
        full.extend_from_slice(&movea_graphics_base_to_a6());
        full.extend_from_slice(body);
        full.push(RTS);
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &full);
        for (i, &c) in colors.iter().enumerate() {
            mem.write_u16(0x1_8000 + 2 * i as u32, c);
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
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed")
    }

    /// `LoadRGB4(screen->ViewPort, colors, count)` then `GetRGB4(map, entry)`.
    fn load_then_get(colors: &[u16], count: u16, entry: u16) -> i32 {
        let body = [
            0x41EA,
            44, // lea 44(a2),a0: the ViewPort
            move_imm_to_a(1),
            0x0001,
            0x8000, // movea.l #$18000,a1
            0x303C,
            count, // move.w #count,d0
        ];
        let mut full = body.to_vec();
        full.extend_from_slice(&jsr_disp16_a6(-192)); // LoadRGB4
        full.extend_from_slice(&[
            0x206A, 48, // movea.l 48(a2),a0: the ColorMap
            0x303C, entry, // move.w #entry,d0
        ]);
        full.extend_from_slice(&jsr_disp16_a6(-582)); // GetRGB4
        screen_program(&full, colors)
    }

    #[test]
    fn load_rgb4_sets_the_entries_get_rgb4_reads_as_on_real_kickstart() {
        // Kickstart 3.1 and 3.2: LoadRGB4(vp, {$0F00, $00F0}, 2) made
        // entries 0 and 1 $F00 and $0F0.
        assert_eq!(load_then_get(&[0x0F00, 0x00F0], 2, 0), 0x0F00);
        assert_eq!(load_then_get(&[0x0F00, 0x00F0], 2, 1), 0x00F0);
        // Past what was loaded, the default stays (entry 2 is $FFF).
        assert_eq!(load_then_get(&[0x0F00, 0x00F0], 2, 2), 0x0FFF);
        // A count of 0 changes nothing: entry 0 is still $AAA.
        assert_eq!(load_then_get(&[0x0F00], 0, 0), 0x0AAA);
        // Only the low 12 bits are kept.
        assert_eq!(load_then_get(&[0xABCD], 1, 0), 0x0BCD);
    }

    #[test]
    fn the_default_screens_colormap_is_the_workbenchs() {
        // 32 entries: $AAA, $000, $FFF, $68B for the Workbench's four and
        // the rest as the real ones (GetRGB4 on both Kickstarts).
        let get = |entry: u16| {
            let mut body = vec![0x206A, 48, 0x303C, entry];
            body.extend_from_slice(&jsr_disp16_a6(-582));
            screen_program(&body, &[])
        };
        assert_eq!(
            [get(0), get(1), get(2), get(3), get(8), get(31)],
            [0x0AAA, 0x0000, 0x0FFF, 0x068B, 0x0620, 0x0FFF]
        );
        // An entry the map doesn't have is -1, as on a real one.
        assert_eq!(get(32), -1);
        assert_eq!(get(999), -1);
    }

    #[test]
    fn load_rgb4_stops_at_the_end_of_the_map_and_survives_a_missing_one() {
        // 40 colours into a map of 32: entry 31 is the 32nd, nothing past it.
        let colors: Vec<u16> = (0..40).map(|i| 0x0100 + i).collect();
        assert_eq!(load_then_get(&colors, 40, 31), 0x0100 + 31);
        assert_eq!(load_then_get(&colors, 40, 32), -1);
        // A ViewPort with no ColorMap (cleared first: `clr.l 48(a2)`), and
        // a map that isn't there, do nothing and answer -1.
        let mut body = vec![
            0x42AA,
            48,
            0x41EA,
            44,
            move_imm_to_a(1),
            0x0001,
            0x8000,
            0x303C,
            2,
        ];
        body.extend_from_slice(&jsr_disp16_a6(-192)); // LoadRGB4
        body.extend_from_slice(&[0x206A, 48, 0x303C, 0]);
        body.extend_from_slice(&jsr_disp16_a6(-582)); // GetRGB4(NULL, 0)
        assert_eq!(screen_program(&body, &[0x0123, 0x0456]), -1);
        // And a NULL ViewPort.
        let mut body = vec![
            move_imm_to_a(0),
            0,
            0,
            move_imm_to_a(1),
            0x0001,
            0x8000,
            0x303C,
            2,
        ];
        body.extend_from_slice(&jsr_disp16_a6(-192));
        body.extend_from_slice(&[0x7007]); // moveq #7,d0
        assert_eq!(screen_program(&body, &[0x0123, 0x0456]), 7);
    }

    #[test]
    fn the_beam_line_follows_the_time_and_wraps_each_frame() {
        let hz = u64::from(crate::exectask::ECLOCK_PAL_HZ);
        assert_eq!(beam_line(0), 0);
        // 64 microseconds is a line: 46 E-clock ticks (1.41 us each) is 65 us.
        assert_eq!(beam_line(46), 1);
        assert_eq!(beam_line(45), 0, "63.4 us is still the first line");
        // A frame is 313 lines, 20 032 us: 14 210 ticks is 20 031 us.
        assert_eq!(beam_line(14_210), 312);
        assert_eq!(beam_line(14_211), 0, "and then it wraps");
        // A second is 49.9 frames: the line is where the fraction puts it.
        assert_eq!(beam_line(hz), (1_000_000 / 64 % 313) as u32);
        // Never out of 0..=312, whatever the time.
        for ticks in (0..5_000_000).step_by(997) {
            assert!(beam_line(ticks) <= 312);
        }
    }

    #[test]
    fn vbeam_pos_is_a_line_of_a_frame() {
        let mut body = Vec::new();
        body.extend_from_slice(&jsr_disp16_a6(-384)); // VBeamPos
        let line = screen_program(&body, &[]);
        // 0 to 312, the range Kickstart 3.1 and 3.2 gave in Copperline.
        assert!((0..=312).contains(&line), "line {line}");
    }

    #[test]
    fn end_to_end_open_font_wrong_name_fails() {
        let ta_addr: u32 = 0x1_8100;
        let mut words = vec![move_imm_to_a(0), (ta_addr >> 16) as u16, ta_addr as u16];
        words.extend_from_slice(&jsr_disp16_a6(-72)); // OpenFont
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"garnet.font", 8, &words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    #[test]
    fn end_to_end_open_font_wrong_size_fails() {
        let ta_addr: u32 = 0x1_8100;
        let mut words = vec![move_imm_to_a(0), (ta_addr >> 16) as u16, ta_addr as u16];
        words.extend_from_slice(&jsr_disp16_a6(-72)); // OpenFont
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 9, &words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0);
    }

    #[test]
    fn end_to_end_set_font_copies_metrics_into_rastport() {
        let ta_addr: u32 = 0x1_8100;
        let rp_addr: u32 = 0x1_8200;
        let mut words = vec![move_imm_to_a(0), (ta_addr >> 16) as u16, ta_addr as u16];
        words.extend_from_slice(&jsr_disp16_a6(-72)); // OpenFont -> D0
        words.push(0x2040); // MOVEA.L D0,A0 (the font)
        words.extend_from_slice(&[
            move_imm_to_a(1), // A1 = &RastPort
            (rp_addr >> 16) as u16,
            rp_addr as u16,
        ]);
        words.extend_from_slice(&jsr_disp16_a6(-66)); // SetFont
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 8, &words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        let font = rt.memory().read_u32(rp_addr + RP_FONT);
        assert_ne!(font, 0, "rp_Font should hold the opened TextFont");
        assert_eq!(rt.memory().read_u16(rp_addr + RP_TXHEIGHT), 8);
        assert_eq!(rt.memory().read_u16(rp_addr + RP_TXWIDTH), 8);
        assert_eq!(rt.memory().read_u16(rp_addr + RP_TXBASELINE), 6);
        assert_eq!(rt.memory().read_u16(rp_addr + RP_TXSPACING), 0);
        assert_eq!(rt.memory().read_u16(font + TF_YSIZE), 8);
    }

    #[test]
    fn end_to_end_set_font_null_font_is_a_no_op() {
        let rp_addr: u32 = 0x1_8200;
        let mut words = vec![
            move_imm_to_a(0), // A0 = NULL font
            0,
            0,
            move_imm_to_a(1), // A1 = &RastPort
            (rp_addr >> 16) as u16,
            rp_addr as u16,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-66)); // SetFont
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 8, &words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            rt.memory().read_u32(rp_addr + RP_FONT),
            0,
            "NULL SetFont should leave the RastPort untouched"
        );
    }

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }

    #[test]
    fn end_to_end_pen_mode_and_position_setters_store_into_rastport() {
        let rp_addr: u32 = 0x1_8200;
        let mut words = vec![
            move_imm_to_a(1), // A1 = &RastPort (kept across all calls)
            (rp_addr >> 16) as u16,
            rp_addr as u16,
            move_imm_to_d(0), // D0 = pen 3
            0,
            3,
        ];
        words.extend_from_slice(&jsr_disp16_a6(-342)); // SetAPen
        words.extend_from_slice(&[move_imm_to_d(0), 0, 1]);
        words.extend_from_slice(&jsr_disp16_a6(-348)); // SetBPen
        words.extend_from_slice(&[move_imm_to_d(0), 0, 2]);
        words.extend_from_slice(&jsr_disp16_a6(-354)); // SetDrMd (COMPLEMENT)
        words.extend_from_slice(&[
            move_imm_to_d(0), // D0 = x 100
            0,
            100,
            move_imm_to_d(1), // D1 = y 50
            0,
            50,
        ]);
        words.extend_from_slice(&jsr_disp16_a6(-240)); // Move
        words.extend_from_slice(&[
            move_imm_to_d(0), // D0 = x 200
            0,
            200,
            move_imm_to_d(1), // D1 = y 80
            0,
            80,
        ]);
        words.extend_from_slice(&jsr_disp16_a6(-246)); // Draw
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 8, &words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(rt.memory().read_u8(rp_addr + RP_FGPEN), 3);
        assert_eq!(rt.memory().read_u8(rp_addr + RP_BGPEN), 1);
        assert_eq!(rt.memory().read_u8(rp_addr + RP_DRAWMODE), 2);
        // Draw moved the pen to its endpoint, past Move's position.
        assert_eq!(rt.memory().read_u16(rp_addr + RP_CP_X), 200);
        assert_eq!(rt.memory().read_u16(rp_addr + RP_CP_Y), 80);
    }

    #[test]
    fn end_to_end_text_length_and_text_advance_use_real_topaz_width() {
        let ta_addr: u32 = 0x1_8100;
        let rp_addr: u32 = 0x1_8200;
        let mut words = vec![move_imm_to_a(0), (ta_addr >> 16) as u16, ta_addr as u16];
        words.extend_from_slice(&jsr_disp16_a6(-72)); // OpenFont -> D0
        words.push(0x2040); // MOVEA.L D0,A0 (the font)
        words.extend_from_slice(&[
            move_imm_to_a(1), // A1 = &RastPort
            (rp_addr >> 16) as u16,
            rp_addr as u16,
        ]);
        words.extend_from_slice(&jsr_disp16_a6(-66)); // SetFont
        // Text(rp, str, 5): string pointer doesn't matter for width
        // math (fixed-width font), reuse the TextAttr address.
        words.extend_from_slice(&[
            move_imm_to_d(0), // D0 = count 5
            0,
            5,
        ]);
        words.extend_from_slice(&jsr_disp16_a6(-60)); // Text
        words.extend_from_slice(&[move_imm_to_d(0), 0, 5]);
        words.extend_from_slice(&jsr_disp16_a6(-54)); // TextLength -> D0
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 8, &words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 40, "TextLength(5 chars) should be 5 * 8 pixels");
        assert_eq!(
            rt.memory().read_u16(rp_addr + RP_CP_X),
            40,
            "Text should advance cp_x by the rendered width"
        );
    }

    #[test]
    fn end_to_end_open_close_font_round_trip() {
        let ta_addr: u32 = 0x1_8100;
        let mut words = vec![move_imm_to_a(0), (ta_addr >> 16) as u16, ta_addr as u16];
        words.extend_from_slice(&jsr_disp16_a6(-72)); // OpenFont -> D0
        words.push(0x2240); // MOVEA.L D0,A1
        words.extend_from_slice(&jsr_disp16_a6(-78)); // CloseFont
        words.push(RTS);
        let mut rt = runtime_with_program_and_text_attr(b"topaz.font", 8, &words);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
    }
}
