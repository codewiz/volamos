//! `scsi.device` over host disk images (issue #461, stage 1).
//!
//! The device is always on `ExecBase.DeviceList`, as a Kickstart's driver
//! is; a `-D`/`--disk` image gives it a unit, and with none it has no
//! units at all, so `OpenDevice` fails the way it does on a controller
//! with nothing attached ([`HFERR_NOBOARD`] for a unit of 100 or more, the
//! encoding `devices/scsidisk.h` documents, [`TDERR_BADUNITNUM`]
//! otherwise). Every request completes inside `BeginIO`: the host file
//! read or write is the whole of the work, so there is nothing to wait for
//! and nothing to defer (see [`crate::execio`]'s module doc for how a
//! finished request is replied).
//!
//! # What a unit answers
//!
//! The commands of `devices/trackdisk.h`, the 64-bit `TD_*64` and
//! new-style `NSCMD_*` forms (`devices/newstyle.h`), the `ETD_*` forms
//! that carry a change count, and `HD_SCSICMD` direct SCSI. [`COMMANDS`]
//! is exactly the set implemented, and is also the list
//! `NSCMD_DEVICEQUERY` hands out, which clients such as devsoak check
//! against what the device really accepts.
//!
//! Real `scsi.device` answers `ETD_*` with `IOERR_NOCMD`; this one
//! implements them (the count starts at 1 and never changes, as the media is fixed)
//! because a filesystem handler asks for them when `TD_CHANGENUM` works.
//!
//! `TD_RAWREAD`/`TD_RAWWRITE`/`TD_GETDRIVETYPE`/`TD_GETNUMTRACKS` are not
//! implemented, as in real `scsi.device`: they answer `IOERR_NOCMD` and
//! are not listed.
//!
//! # Removable media
//!
//! A unit given `,removable` has media that `TD_EJECT` (and `START STOP
//! UNIT` with LOEJ) takes out and puts back. Each change adds one to the
//! change count `TD_CHANGENUM` reports (an eject and an insert make two),
//! flips `TD_CHANGESTATE`, and `Cause`s every interrupt a client left with
//! `TD_ADDCHANGEINT` or `TD_REMOVE` (through the software-interrupt queue,
//! so each runs as the call that changed the media returns). With no media
//! a read, write, format or seek is `TDERR_DISKCHANGED`, and `TEST UNIT
//! READY` is NOT READY.
//!
//! `TD_ADDCHANGEINT` is a request the unit **keeps**: it is not replied
//! until `TD_REMCHANGEINT` (on any request carrying the same `Interrupt`)
//! or `AbortIO` ends it (`IOERR_ABORTED`). `CMD_STOP` holds back reads,
//! writes, formats and seeks until `CMD_START` or `CMD_RESET` runs them in
//! order; `CMD_FLUSH` aborts them instead.
//!
//! # Errors
//!
//! A request's checks run in this order, and the first failure is the
//! answer, with `io_Actual` 0 and nothing transferred: an `ETD_*` count
//! older than the unit's (`TDERR_DISKCHANGED`), a 32-bit command that
//! would cross the 4 GiB line (`IOERR_BADADDRESS`; the autodoc says such
//! a command "can only reach data below the 4GB barrier"), a write to a
//! read-only image (`TDERR_WRITEPROT`, before the bounds so a write probe
//! at a valid offset gets exactly that), a length that is not whole
//! sectors (`IOERR_BADLENGTH`, as scsi.device 47.4), an offset that is not
//! sector aligned or a range past the end (`IOERR_BADADDRESS`), and a
//! data pointer outside the guest's memory (`IOERR_BADADDRESS`). A zero
//! length succeeds without touching the buffer. A host I/O error is
//! `TDERR_NOTSPECIFIED`.
//!
//! Sources: NDK 3.2 `devices/trackdisk.h`, `devices/scsidisk.h`,
//! `devices/newstyle.h`, `exec/errors.h`; autodocs `trackdisk.doc`,
//! `scsidisk.doc`; the command semantics were checked against devsoak's
//! expectations (`~/src/devsoak`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use crate::cpu::Cpu;
use crate::diskimage::{BlockDevice, Geometry, SECTOR_SIZE, SharedBlockDevice};
use crate::dispatch::{DispatchError, HandlerContext, LibraryTable, SCSI_DEVICE_BASE};
use crate::execio::{
    BeginIo, DeviceDriver, DeviceRegistry, IO_COMMAND_OFFSET, IO_ERROR_OFFSET, IO_UNIT_OFFSET,
    IOERR_NOCMD, IoCall,
};
use crate::memory::AddressSpace;
use crate::taskswitch::TaskScheduler;

pub const NAME: &str = "scsi.device";

// `exec/errors.h`.
pub(crate) const IOERR_BADLENGTH: i8 = -4;
pub(crate) const IOERR_BADADDRESS: i8 = -5;
// `devices/trackdisk.h`.
const TDERR_NOTSPECIFIED: i8 = 20;
const TDERR_WRITEPROT: i8 = 28;
const TDERR_DISKCHANGED: i8 = 29;
const TDERR_BADUNITNUM: i8 = 32;
const IOERR_ABORTED: i8 = -2;
// `devices/scsidisk.h`.
const HFERR_BADSTATUS: i8 = 45;
const HFERR_NOBOARD: i8 = 50;

// `IOStdReq` / `IOExtTD` fields past `IORequest`'s (`exec/io.h`,
// `devices/trackdisk.h`).
const IO_ACTUAL: u32 = 32;
const IO_LENGTH: u32 = 36;
const IO_DATA: u32 = 40;
const IO_OFFSET: u32 = 44;
const IOTD_COUNT: u32 = 48;

// Commands (`exec/io.h`, `devices/trackdisk.h`, `devices/newstyle.h`).
const CMD_RESET: u16 = 1;
const CMD_READ: u16 = 2;
const CMD_WRITE: u16 = 3;
const CMD_STOP: u16 = 6;
const CMD_START: u16 = 7;
const CMD_UPDATE: u16 = 4;
const CMD_CLEAR: u16 = 5;
const CMD_FLUSH: u16 = 8;
const TD_MOTOR: u16 = 9;
const TD_SEEK: u16 = 10;
const TD_FORMAT: u16 = 11;
const TD_REMOVE: u16 = 12;
const TD_CHANGENUM: u16 = 13;
const TD_CHANGESTATE: u16 = 14;
const TD_PROTSTATUS: u16 = 15;
const TD_ADDCHANGEINT: u16 = 20;
const TD_REMCHANGEINT: u16 = 21;
const TD_GETGEOMETRY: u16 = 22;
const TD_EJECT: u16 = 23;
const TD_READ64: u16 = 24;
const TD_WRITE64: u16 = 25;
const TD_SEEK64: u16 = 26;
const TD_FORMAT64: u16 = 27;
const HD_SCSICMD: u16 = 28;
const NSCMD_DEVICEQUERY: u16 = 0x4000;
const NSCMD_TD_READ64: u16 = 0xC000;
const NSCMD_TD_WRITE64: u16 = 0xC001;
const NSCMD_TD_SEEK64: u16 = 0xC002;
const NSCMD_TD_FORMAT64: u16 = 0xC003;
const NSCMD_ETD_READ64: u16 = 0xE000;
const NSCMD_ETD_WRITE64: u16 = 0xE001;
const NSCMD_ETD_SEEK64: u16 = 0xE002;
const NSCMD_ETD_FORMAT64: u16 = 0xE003;
/// `TDF_EXTCOM`: the `ETD_*` form of a command.
const TDF_EXTCOM: u16 = 0x8000;
const ETD_READ: u16 = TDF_EXTCOM | CMD_READ;
const ETD_WRITE: u16 = TDF_EXTCOM | CMD_WRITE;
const ETD_UPDATE: u16 = TDF_EXTCOM | CMD_UPDATE;
const ETD_CLEAR: u16 = TDF_EXTCOM | CMD_CLEAR;
const ETD_MOTOR: u16 = TDF_EXTCOM | TD_MOTOR;
const ETD_SEEK: u16 = TDF_EXTCOM | TD_SEEK;
const ETD_FORMAT: u16 = TDF_EXTCOM | TD_FORMAT;

/// Every command a unit implements, which is also `NSCMD_DEVICEQUERY`'s
/// `SupportedCommands` list (before its terminating 0).
pub const COMMANDS: &[u16] = &[
    CMD_RESET,
    CMD_READ,
    CMD_WRITE,
    CMD_UPDATE,
    CMD_CLEAR,
    CMD_STOP,
    CMD_START,
    CMD_FLUSH,
    TD_MOTOR,
    TD_SEEK,
    TD_FORMAT,
    TD_REMOVE,
    TD_CHANGENUM,
    TD_CHANGESTATE,
    TD_PROTSTATUS,
    TD_ADDCHANGEINT,
    TD_REMCHANGEINT,
    TD_GETGEOMETRY,
    TD_EJECT,
    TD_READ64,
    TD_WRITE64,
    TD_SEEK64,
    TD_FORMAT64,
    HD_SCSICMD,
    NSCMD_DEVICEQUERY,
    NSCMD_TD_READ64,
    NSCMD_TD_WRITE64,
    NSCMD_TD_SEEK64,
    NSCMD_TD_FORMAT64,
    ETD_READ,
    ETD_WRITE,
    ETD_UPDATE,
    ETD_CLEAR,
    ETD_MOTOR,
    ETD_SEEK,
    ETD_FORMAT,
    NSCMD_ETD_READ64,
    NSCMD_ETD_WRITE64,
    NSCMD_ETD_SEEK64,
    NSCMD_ETD_FORMAT64,
];

/// What a command does, once its width and `ETD_` bit are stripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Reset,
    Read,
    Write,
    Format,
    Seek,
    Update,
    Clear,
    Flush,
    Stop,
    Start,
    Remove,
    AddChangeInt,
    RemChangeInt,
    Eject,
    Motor,
    ChangeNum,
    ChangeState,
    ProtStatus,
    GetGeometry,
    DeviceQuery,
    ScsiCmd,
}

/// A decoded command: its operation, whether its offset is 64-bit, and
/// whether it carries a change count to check.
#[derive(Clone, Copy, Debug)]
struct Decoded {
    op: Op,
    wide: bool,
    etd: bool,
}

fn decode(command: u16) -> Option<Decoded> {
    let d = |op, wide, etd| Some(Decoded { op, wide, etd });
    match command {
        CMD_RESET => d(Op::Reset, false, false),
        CMD_READ => d(Op::Read, false, false),
        CMD_WRITE => d(Op::Write, false, false),
        CMD_UPDATE => d(Op::Update, false, false),
        CMD_CLEAR => d(Op::Clear, false, false),
        CMD_FLUSH => d(Op::Flush, false, false),
        CMD_STOP => d(Op::Stop, false, false),
        CMD_START => d(Op::Start, false, false),
        TD_REMOVE => d(Op::Remove, false, false),
        TD_ADDCHANGEINT => d(Op::AddChangeInt, false, false),
        TD_REMCHANGEINT => d(Op::RemChangeInt, false, false),
        TD_EJECT => d(Op::Eject, false, false),
        TD_MOTOR => d(Op::Motor, false, false),
        TD_SEEK => d(Op::Seek, false, false),
        TD_FORMAT => d(Op::Format, false, false),
        TD_CHANGENUM => d(Op::ChangeNum, false, false),
        TD_CHANGESTATE => d(Op::ChangeState, false, false),
        TD_PROTSTATUS => d(Op::ProtStatus, false, false),
        TD_GETGEOMETRY => d(Op::GetGeometry, false, false),
        TD_READ64 | NSCMD_TD_READ64 => d(Op::Read, true, false),
        TD_WRITE64 | NSCMD_TD_WRITE64 => d(Op::Write, true, false),
        TD_SEEK64 | NSCMD_TD_SEEK64 => d(Op::Seek, true, false),
        TD_FORMAT64 | NSCMD_TD_FORMAT64 => d(Op::Format, true, false),
        HD_SCSICMD => d(Op::ScsiCmd, false, false),
        NSCMD_DEVICEQUERY => d(Op::DeviceQuery, false, false),
        ETD_READ => d(Op::Read, false, true),
        ETD_WRITE => d(Op::Write, false, true),
        ETD_UPDATE => d(Op::Update, false, true),
        ETD_CLEAR => d(Op::Clear, false, true),
        ETD_MOTOR => d(Op::Motor, false, true),
        ETD_SEEK => d(Op::Seek, false, true),
        ETD_FORMAT => d(Op::Format, false, true),
        NSCMD_ETD_READ64 => d(Op::Read, true, true),
        NSCMD_ETD_WRITE64 => d(Op::Write, true, true),
        NSCMD_ETD_SEEK64 => d(Op::Seek, true, true),
        NSCMD_ETD_FORMAT64 => d(Op::Format, true, true),
        _ => None,
    }
}

/// `struct Unit` (`exec/devices.h`): a `MsgPort` (34 bytes), `unit_flags`,
/// `unit_pad`, `unit_OpenCnt`. What a request's `io_Unit` points at.
pub const UNIT_STRUCT_SIZE: u32 = 38;

/// The state of a unit's media, shared with the nested runtimes
/// `System()`/`Execute()` start: a command such as `tdeject`, run that
/// way, ejects the disk the parent's guest is using. Each runtime fires
/// its own change interrupts when it sees `changes` move.
#[derive(Debug)]
pub struct SharedMedia {
    present: Cell<bool>,
    /// What `TD_CHANGENUM` reports.
    count: Cell<u32>,
    /// How many times the media has changed, for noticing a change made
    /// elsewhere.
    changes: Cell<u64>,
}

/// A unit's disk and media, as a nested runtime gets it from the one that
/// started it.
#[derive(Clone)]
pub struct SharedDisk {
    number: u32,
    dev: SharedBlockDevice,
    media: Rc<SharedMedia>,
    label: String,
    removable: bool,
    /// Worked out once, when the image was added: nested runtimes share it
    /// and do not read the disk's partition table again.
    geometry: Geometry,
}

/// One disk behind `scsi.device`.
pub struct ScsiUnit {
    number: u32,
    dev: SharedBlockDevice,
    media: Rc<SharedMedia>,
    /// The `media.changes` this runtime has already acted on.
    seen_changes: u64,
    geometry: Geometry,
    /// The guest `struct Unit` that `io_Unit` holds. One per unit, not per
    /// open: every request copied from an opened one has to resolve to the
    /// unit, which is why real drivers hand out their unit structure.
    unit_struct: u32,
    label: String,
    open_count: u16,
    motor_on: bool,
    /// The last CHECK CONDITION's key, ASC and ASCQ, for `REQUEST SENSE`.
    last_sense: Sense,
    /// `,removable`: `TD_EJECT` and `START STOP UNIT` take the media out.
    removable: bool,
    /// `CMD_STOP` is in effect: transfers queue in `held` until `CMD_START`.
    stopped: bool,
    /// `TD_ADDCHANGEINT` requests the unit keeps: `(request, Interrupt*)`.
    change_ints: Vec<(u32, u32)>,
    /// `TD_REMOVE`'s single `Interrupt*`, 0 for none.
    remove_int: u32,
    /// Requests held back by `CMD_STOP`, in arrival order.
    held: VecDeque<u32>,
}

impl ScsiUnit {
    fn total_bytes(&self) -> u64 {
        self.geometry.total_sectors * u64::from(SECTOR_SIZE)
    }

    /// The last opener has closed the unit, and with it goes the right to
    /// have interrupts caused or requests answered: the memory they name
    /// may be freed by now.
    fn drop_registrations(&mut self) {
        self.change_ints.clear();
        self.remove_int = 0;
        self.held.clear();
    }

    fn media_present(&self) -> bool {
        self.media.present.get()
    }

    fn change_count(&self) -> u32 {
        self.media.count.get()
    }

    fn read_only(&self) -> bool {
        self.dev.borrow().read_only()
    }
}

/// The units of `scsi.device`.
#[derive(Default)]
pub struct ScsiDevice {
    units: BTreeMap<u32, ScsiUnit>,
    open_count: u16,
}

impl ScsiDevice {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lowest unit number not yet taken.
    pub fn next_free_unit(&self) -> u32 {
        (0..).find(|n| !self.units.contains_key(n)).unwrap_or(0)
    }

    /// The unit whose image is the file named `label` (a canonical path),
    /// if any.
    pub fn unit_of_image(&self, label: &std::path::Path) -> Option<u32> {
        let label = label.display().to_string();
        self.units
            .values()
            .find(|unit| unit.label == label)
            .map(|unit| unit.number)
    }

    /// The disk behind unit `number`, shared with whatever else uses it.
    pub fn device_of(&self, number: u32) -> Option<SharedBlockDevice> {
        self.units.get(&number).map(|unit| Rc::clone(&unit.dev))
    }

    pub fn has_unit(&self, number: u32) -> bool {
        self.units.contains_key(&number)
    }

    /// Adds a unit. `unit_struct` is its guest `struct Unit`, which the
    /// caller has allocated and zeroed; `label` names it for `--snoop`.
    pub fn add_unit(
        &mut self,
        number: u32,
        mut dev: Box<dyn BlockDevice>,
        unit_struct: u32,
        label: String,
        removable: bool,
    ) {
        let geometry = crate::rdbdisk::geometry_of(&mut *dev);
        self.add_unit_with(number, dev, unit_struct, label, removable, geometry);
    }

    /// As [`ScsiDevice::add_unit`], for a caller that has already worked out
    /// the disk's geometry (and read its partition table to do it).
    pub fn add_unit_with(
        &mut self,
        number: u32,
        dev: Box<dyn BlockDevice>,
        unit_struct: u32,
        label: String,
        removable: bool,
        geometry: Geometry,
    ) {
        let dev: SharedBlockDevice = Rc::new(RefCell::new(dev));
        let media = Rc::new(SharedMedia {
            present: Cell::new(true),
            // A disk has been inserted once, as on a real drive: a count
            // starts above 0, so an ETD request can be stale.
            count: Cell::new(1),
            changes: Cell::new(0),
        });
        self.attach(
            SharedDisk {
                number,
                dev,
                media,
                label,
                removable,
                geometry,
            },
            unit_struct,
        );
    }

    /// Adds the unit `disk` describes, which another runtime already has:
    /// the disk and its media state are shared, the guest-side state
    /// (`unit_struct`, open counts, held requests) is this runtime's own.
    pub fn attach(&mut self, disk: SharedDisk, unit_struct: u32) {
        let geometry = disk.geometry;
        self.units.insert(
            disk.number,
            ScsiUnit {
                number: disk.number,
                seen_changes: disk.media.changes.get(),
                dev: disk.dev,
                media: disk.media,
                geometry,
                unit_struct,
                label: disk.label,
                open_count: 0,
                motor_on: false,
                last_sense: Sense::NONE,
                removable: disk.removable,
                stopped: false,
                change_ints: Vec::new(),
                remove_int: 0,
                held: VecDeque::new(),
            },
        );
    }

    /// Every unit, for a nested runtime to [`Self::attach`].
    pub fn shared_disks(&self) -> Vec<SharedDisk> {
        self.units
            .values()
            .map(|unit| SharedDisk {
                number: unit.number,
                dev: Rc::clone(&unit.dev),
                media: Rc::clone(&unit.media),
                label: unit.label.clone(),
                removable: unit.removable,
                geometry: unit.geometry,
            })
            .collect()
    }

    /// Causes the interrupts for any media change another runtime made
    /// since this one last looked, on every unit: called as a nested
    /// `Execute()`/`System()` returns.
    pub(crate) fn notice_changes<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
    ) {
        for unit in self.units.values_mut() {
            unit.sync_shared(mem, tasks);
        }
    }

    /// Syncs every writable unit, as the run ends. Errors are returned
    /// with the unit they belong to.
    pub fn close_all(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        for unit in self.units.values_mut() {
            if let Err(e) = unit.dev.borrow_mut().sync() {
                errors.push(format!(
                    "scsi.device unit {}: sync failed: {e}",
                    unit.number
                ));
            }
        }
        errors
    }

    fn unit_by_struct(&mut self, unit_struct: u32) -> Option<&mut ScsiUnit> {
        self.units
            .values_mut()
            .find(|unit| unit.unit_struct == unit_struct)
    }
}

impl Drop for ScsiDevice {
    /// The backstop for a run that ends without `CMD_UPDATE`: sync each
    /// writable image before its file (and lock) is closed.
    fn drop(&mut self) {
        let _ = self.close_all();
    }
}

// --- The guest-visible device: header, vectors, driver ------------------

/// Where `NSCMD_DEVICEQUERY`'s `SupportedCommands` list sits in the base
/// chunk, after the `struct Library` header, the name and the id string.
const NSD_LIST_OFFSET: u32 = 96;
const ID_STRING: &[u8] = b"scsi.device 40.10 (volamos disk image)\r\n\0";

/// Writes the device's `struct Library` header, name, id string and the
/// `SupportedCommands` list at [`SCSI_DEVICE_BASE`], and links the node
/// onto `ExecBase.DeviceList`. The list header must already be set up.
pub(crate) fn install_scsi_device(mem: &mut dyn AddressSpace, device_list: u32) {
    let base = SCSI_DEVICE_BASE;
    crate::dispatch::write_library_node(mem, base);
    mem.write_u8(
        base + crate::dispatch::LIB_NODE_TYPE_OFFSET,
        3, // NT_DEVICE
    );
    let name = base + 34;
    for (i, &b) in NAME.as_bytes().iter().chain(&[0]).enumerate() {
        mem.write_u8(name + i as u32, b);
    }
    let id = base + 48;
    for (i, &b) in ID_STRING.iter().enumerate() {
        mem.write_u8(id + i as u32, b);
    }
    mem.write_u32(base + crate::execlist::LN_NAME, name);
    mem.write_u32(base + 24, id); // lib_IdString
    let list = base + NSD_LIST_OFFSET;
    for (i, &command) in COMMANDS.iter().chain(&[0]).enumerate() {
        mem.write_u16(list + 2 * i as u32, command);
    }
    crate::execlist::add_tail_impl(mem, device_list, base);
}

/// Registers `scsi.device`'s driver and its six standard vectors.
pub(crate) fn register_scsi_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    devices: &mut DeviceRegistry<C>,
) {
    crate::execio::register_device(
        table,
        mem,
        devices,
        DeviceDriver {
            name: NAME,
            base: SCSI_DEVICE_BASE,
            open: scsi_open::<C>,
            close: scsi_close::<C>,
            begin_io: scsi_begin_io::<C>,
            abort_io: scsi_abort_io::<C>,
            wait_io: crate::execio::wait_for_reply::<C>,
        },
    );
}

const LIB_OPENCNT: u32 = 32;

/// `Open`: the unit must exist. A unit of 100 or more names another
/// controller board (`devices/scsidisk.h`), which is `HFERR_NoBoard` --
/// what scsi.device 47.4 answers devsoak's probe of unit 999; a unit on
/// board 0 with no image is `TDERR_BadUnitNum`, as trackdisk and lide say.
fn scsi_open<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    unit: u32,
    _flags: u32,
) -> Result<i8, DispatchError> {
    let Some(found) = ctx.disks.units.get_mut(&unit) else {
        return Ok(if unit >= 100 {
            HFERR_NOBOARD
        } else {
            TDERR_BADUNITNUM
        });
    };
    found.open_count += 1;
    ctx.disks.open_count += 1;
    ctx.mem
        .write_u32(ioreq + crate::execio::IO_DEVICE_OFFSET, SCSI_DEVICE_BASE);
    ctx.mem.write_u32(ioreq + IO_UNIT_OFFSET, found.unit_struct);
    ctx.mem.write_u16(found.unit_struct + 36, found.open_count); // unit_OpenCnt
    ctx.mem
        .write_u16(SCSI_DEVICE_BASE + LIB_OPENCNT, ctx.disks.open_count);
    *ctx.call_detail = Some(format!(
        "device \"{NAME}\" unit {} -> {} ({}, {} blocks)",
        found.number,
        found.label,
        if found.dev.borrow().read_only() {
            "read-only"
        } else {
            "read-write"
        },
        found.dev.borrow().total_blocks()
    ));
    Ok(0)
}

/// `Close`: drops the open counts. Never expunges.
fn scsi_close<C: Cpu>(ctx: &mut HandlerContext<'_, C>, ioreq: u32) -> Result<(), DispatchError> {
    let unit_struct = ctx.mem.read_u32(ioreq + IO_UNIT_OFFSET);
    if let Some(unit) = ctx.disks.unit_by_struct(unit_struct) {
        unit.open_count = unit.open_count.saturating_sub(1);
        let count = unit.open_count;
        if count == 0 {
            unit.drop_registrations();
        }
        ctx.mem.write_u16(unit_struct + 36, count);
        ctx.disks.open_count = ctx.disks.open_count.saturating_sub(1);
        ctx.mem
            .write_u16(SCSI_DEVICE_BASE + LIB_OPENCNT, ctx.disks.open_count);
    }
    Ok(())
}

/// `BeginIO`: runs the command to completion.
fn scsi_begin_io<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<BeginIo, DispatchError> {
    let unit_struct = ctx.mem.read_u32(ioreq + IO_UNIT_OFFSET);
    let Some(unit) = ctx.disks.unit_by_struct(unit_struct) else {
        return Err(call.fail(format!(
            "request {ioreq:#010x}: io_Unit {unit_struct:#010x} is not a scsi.device unit"
        )));
    };
    Ok(match execute(unit, &mut *ctx.mem, &mut *ctx.tasks, ioreq) {
        Exec::Done(_) => BeginIo::Done,
        Exec::Kept => BeginIo::Pending,
    })
}

/// `AbortIO`: a request the unit is keeping (a change interrupt, or one
/// held by `CMD_STOP`) ends with `IOERR_ABORTED`; every other request was
/// complete before `BeginIO` returned, so aborting it does nothing.
fn scsi_abort_io<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
) -> Result<u32, DispatchError> {
    let unit_struct = ctx.mem.read_u32(ioreq + IO_UNIT_OFFSET);
    if let Some(unit) = ctx.disks.unit_by_struct(unit_struct) {
        abort_kept(unit, &mut *ctx.mem, &mut *ctx.tasks, ioreq);
    }
    Ok(0)
}

// --- Commands ------------------------------------------------------------

/// How a command ended: done (with its `io_Error`), or kept by the unit
/// to be replied later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exec {
    Done(i8),
    Kept,
}

/// Runs the command in `ioreq` against `unit` and stores `io_Error` (and,
/// where the command has one, `io_Actual`). A request the unit keeps
/// (`TD_ADDCHANGEINT`, a transfer held by `CMD_STOP`) leaves `io_Error` 0
/// and is replied by whatever ends it.
pub(crate) fn execute<M: AddressSpace>(
    unit: &mut ScsiUnit,
    mem: &mut M,
    tasks: &mut TaskScheduler,
    ioreq: u32,
) -> Exec {
    unit.sync_shared(mem, tasks);
    let command = mem.read_u16(ioreq + IO_COMMAND_OFFSET);
    let outcome = match decode(command) {
        Some(decoded) => run(unit, mem, tasks, ioreq, decoded),
        None => Exec::Done(IOERR_NOCMD),
    };
    match outcome {
        Exec::Done(error) => mem.write_u8(ioreq + IO_ERROR_OFFSET, error as u8),
        Exec::Kept => mem.write_u8(ioreq + IO_ERROR_OFFSET, 0),
    }
    outcome
}

/// Ends a request the unit is keeping, with `IOERR_ABORTED`, and replies
/// it. Does nothing for any other request.
fn abort_kept<M: AddressSpace>(
    unit: &mut ScsiUnit,
    mem: &mut M,
    tasks: &mut TaskScheduler,
    ioreq: u32,
) {
    let was_kept = if let Some(at) = unit.change_ints.iter().position(|&(r, _)| r == ioreq) {
        unit.change_ints.remove(at);
        true
    } else if let Some(at) = unit.held.iter().position(|&r| r == ioreq) {
        unit.held.remove(at);
        true
    } else {
        false
    };
    if was_kept {
        reply_aborted(mem, tasks, ioreq);
    }
}

/// Replies a request the unit was keeping with `IOERR_ABORTED`.
fn reply_aborted<M: AddressSpace>(mem: &mut M, tasks: &mut TaskScheduler, ioreq: u32) {
    mem.write_u8(ioreq + IO_ERROR_OFFSET, IOERR_ABORTED as u8);
    mem.write_u32(ioreq + IO_ACTUAL, 0);
    crate::execio::reply_io_request(mem, tasks, ioreq);
}

/// Runs and replies every request `CMD_STOP` held back, in order.
fn release_held<M: AddressSpace>(unit: &mut ScsiUnit, mem: &mut M, tasks: &mut TaskScheduler) {
    while let Some(ioreq) = unit.held.pop_front() {
        let command = mem.read_u16(ioreq + IO_COMMAND_OFFSET);
        let error = match decode(command) {
            Some(d) => transfer_checked(unit, mem, ioreq, d),
            None => IOERR_NOCMD,
        };
        mem.write_u8(ioreq + IO_ERROR_OFFSET, error as u8);
        crate::execio::reply_io_request(mem, tasks, ioreq);
    }
}

impl ScsiUnit {
    /// Puts the media in or takes it out: the change count goes up and
    /// every interrupt a client left is queued (each runs as the call that
    /// changed the media returns). Nothing happens if the media is already
    /// as asked.
    fn set_media<M: AddressSpace>(
        &mut self,
        mem: &mut M,
        tasks: &mut TaskScheduler,
        present: bool,
    ) {
        if self.media_present() == present {
            return;
        }
        self.media.present.set(present);
        self.media.count.set(self.media.count.get() + 1);
        let changes = self.media.changes.get() + 1;
        self.media.changes.set(changes);
        // This runtime is the one that made the change: it fires its own
        // interrupts below, and must not fire them again when it next
        // looks for changes made elsewhere.
        self.seen_changes = changes;
        self.fire_change_ints(mem, tasks);
    }

    /// Queues every interrupt a client left, as the media changing does.
    fn fire_change_ints<M: AddressSpace>(&self, mem: &mut M, tasks: &mut TaskScheduler) {
        let source = format!("scsi.device unit {}: change interrupt", self.number);
        let nodes: Vec<u32> = self
            .change_ints
            .iter()
            .map(|&(_, node)| node)
            .chain((self.remove_int != 0).then_some(self.remove_int))
            .collect();
        for node in nodes {
            tasks.softints.queue_for_device(mem, &source, node);
        }
    }

    /// Notices a media change made by another runtime (a command the
    /// guest started with `Execute()`, say) since this one last looked,
    /// and causes this runtime's interrupts for it.
    fn sync_shared<M: AddressSpace>(&mut self, mem: &mut M, tasks: &mut TaskScheduler) {
        let changes = self.media.changes.get();
        if changes != self.seen_changes {
            self.seen_changes = changes;
            self.fire_change_ints(mem, tasks);
        }
    }
}

/// A transfer with the checks that come before it: media in the drive.
fn transfer_checked<M: AddressSpace>(
    unit: &mut ScsiUnit,
    mem: &mut M,
    ioreq: u32,
    d: Decoded,
) -> i8 {
    if !unit.media_present() {
        mem.write_u32(ioreq + IO_ACTUAL, 0);
        return TDERR_DISKCHANGED;
    }
    transfer(unit, mem, ioreq, d)
}

fn run<M: AddressSpace>(
    unit: &mut ScsiUnit,
    mem: &mut M,
    tasks: &mut TaskScheduler,
    ioreq: u32,
    d: Decoded,
) -> Exec {
    if d.etd && mem.read_u32(ioreq + IOTD_COUNT) < unit.change_count() {
        mem.write_u32(ioreq + IO_ACTUAL, 0);
        return Exec::Done(TDERR_DISKCHANGED);
    }
    match d.op {
        Op::Read | Op::Write | Op::Format | Op::Seek => {
            if unit.stopped {
                unit.held.push_back(ioreq);
                return Exec::Kept;
            }
            Exec::Done(transfer_checked(unit, mem, ioreq, d))
        }
        Op::Update => Exec::Done(match unit.dev.borrow_mut().sync() {
            Ok(()) => finish(mem, ioreq, 0),
            Err(_) => TDERR_NOTSPECIFIED,
        }),
        Op::Clear => Exec::Done(finish(mem, ioreq, 0)),
        Op::Flush => {
            // Aborts what `CMD_STOP` is holding; change interrupts stay.
            while let Some(held) = unit.held.pop_front() {
                reply_aborted(mem, tasks, held);
            }
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::Stop => {
            unit.stopped = true;
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::Start => {
            unit.stopped = false;
            release_held(unit, mem, tasks);
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::Reset => {
            unit.motor_on = false;
            unit.stopped = false;
            release_held(unit, mem, tasks);
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::Remove => {
            // NULL clears it; anything else must be an interrupt that can
            // be caused, refused now rather than when the disk changes.
            let node = mem.read_u32(ioreq + IO_DATA);
            if node != 0 && crate::execint::SoftInts::validate_node(mem, node).is_err() {
                return Exec::Done(IOERR_BADADDRESS);
            }
            unit.remove_int = node;
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::AddChangeInt => {
            let node = mem.read_u32(ioreq + IO_DATA);
            if mem.read_u32(ioreq + IO_LENGTH) < 22 {
                return Exec::Done(IOERR_BADLENGTH);
            }
            if node == 0 || crate::execint::SoftInts::validate_node(mem, node).is_err() {
                return Exec::Done(IOERR_BADADDRESS);
            }
            unit.change_ints.push((ioreq, node));
            Exec::Kept
        }
        Op::RemChangeInt => {
            // The `Interrupt` that identifies the one to remove; the held
            // request is replied, unless it is this very request (then it
            // completes with this call).
            let node = mem.read_u32(ioreq + IO_DATA);
            let Some(at) = unit.change_ints.iter().position(|&(_, n)| n == node) else {
                return Exec::Done(IOERR_BADADDRESS);
            };
            let (held, _) = unit.change_ints.remove(at);
            if held != ioreq {
                mem.write_u8(held + IO_ERROR_OFFSET, 0);
                crate::execio::reply_io_request(mem, tasks, held);
            }
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::Eject => {
            if !unit.removable {
                return Exec::Done(TDERR_NOTSPECIFIED);
            }
            let eject = mem.read_u32(ioreq + IO_LENGTH) != 0;
            unit.set_media(mem, tasks, !eject);
            Exec::Done(finish(mem, ioreq, 0))
        }
        Op::Motor => {
            // `io_Actual` is the previous state, as the autodoc says.
            let previous = u32::from(unit.motor_on);
            unit.motor_on = mem.read_u32(ioreq + IO_LENGTH) != 0;
            Exec::Done(finish(mem, ioreq, previous))
        }
        Op::ChangeNum => Exec::Done(finish(mem, ioreq, unit.change_count())),
        Op::ChangeState => Exec::Done(finish(mem, ioreq, u32::from(!unit.media_present()))),
        Op::ProtStatus => Exec::Done(finish(mem, ioreq, u32::from(unit.read_only()))),
        Op::GetGeometry => Exec::Done(get_geometry(unit, mem, ioreq)),
        Op::DeviceQuery => Exec::Done(device_query(mem, ioreq)),
        Op::ScsiCmd => Exec::Done(scsi_cmd(unit, mem, tasks, ioreq)),
    }
}

/// Stores `io_Actual` and reports success.
fn finish<M: AddressSpace>(mem: &mut M, ioreq: u32, actual: u32) -> i8 {
    mem.write_u32(ioreq + IO_ACTUAL, actual);
    0
}

/// The most the host moves between the file and guest memory at once.
const CHUNK_BLOCKS: u64 = 2048;

/// `CMD_READ`, `CMD_WRITE`, `TD_FORMAT` and `TD_SEEK` in all their widths:
/// the checks of the module doc, then the transfer.
fn transfer<M: AddressSpace>(unit: &mut ScsiUnit, mem: &mut M, ioreq: u32, d: Decoded) -> i8 {
    let length = mem.read_u32(ioreq + IO_LENGTH);
    let data = mem.read_u32(ioreq + IO_DATA);
    let low = mem.read_u32(ioreq + IO_OFFSET);
    let high = mem.read_u32(ioreq + IO_ACTUAL);
    mem.write_u32(ioreq + IO_ACTUAL, 0);
    let seek = d.op == Op::Seek;
    let offset = if d.wide {
        u64::from(high) << 32 | u64::from(low)
    } else {
        u64::from(low)
    };
    let length = if seek { 0 } else { u64::from(length) };

    if !d.wide && offset + length > 1 << 32 {
        return IOERR_BADADDRESS;
    }
    if matches!(d.op, Op::Write | Op::Format) && unit.read_only() {
        return TDERR_WRITEPROT;
    }
    if length % u64::from(SECTOR_SIZE) != 0 {
        return IOERR_BADLENGTH;
    }
    if offset % u64::from(SECTOR_SIZE) != 0 {
        return IOERR_BADADDRESS;
    }
    if length > 0 && data == 0 {
        return IOERR_BADADDRESS;
    }
    let end = offset.saturating_add(length);
    if end > unit.total_bytes() || (seek && offset >= unit.total_bytes()) {
        return IOERR_BADADDRESS;
    }
    if length == 0 {
        return 0;
    }
    if !mem.is_mapped(data, length as u32) {
        return IOERR_BADADDRESS;
    }
    let lba = offset / u64::from(SECTOR_SIZE);
    let result = if d.op == Op::Read {
        read_to_guest(&mut *unit.dev.borrow_mut(), mem, lba, length, data)
    } else {
        write_from_guest(&mut *unit.dev.borrow_mut(), mem, lba, length, data)
    };
    match result {
        Ok(()) => finish(mem, ioreq, length as u32),
        Err(_) => TDERR_NOTSPECIFIED,
    }
}

/// Reads `bytes` (a whole number of blocks) from block `lba` into guest
/// memory at `data`, a chunk at a time.
fn read_to_guest<M: AddressSpace>(
    dev: &mut dyn BlockDevice,
    mem: &mut M,
    mut lba: u64,
    bytes: u64,
    data: u32,
) -> std::io::Result<()> {
    let mut done = 0u64;
    let mut buf = Vec::new();
    while done < bytes {
        let step = (bytes - done).min(CHUNK_BLOCKS * u64::from(SECTOR_SIZE));
        buf.resize(step as usize, 0);
        dev.read_blocks(lba, &mut buf)?;
        for (i, &b) in buf.iter().enumerate() {
            mem.write_u8(data.wrapping_add((done + i as u64) as u32), b);
        }
        done += step;
        lba += step / u64::from(SECTOR_SIZE);
    }
    Ok(())
}

/// Writes `bytes` of guest memory at `data` to block `lba` on.
fn write_from_guest<M: AddressSpace>(
    dev: &mut dyn BlockDevice,
    mem: &mut M,
    mut lba: u64,
    bytes: u64,
    data: u32,
) -> std::io::Result<()> {
    let mut done = 0u64;
    let mut buf = Vec::new();
    while done < bytes {
        let step = (bytes - done).min(CHUNK_BLOCKS * u64::from(SECTOR_SIZE));
        buf.clear();
        buf.extend((0..step).map(|i| mem.read_u8(data.wrapping_add((done + i) as u32))));
        dev.write_blocks(lba, &buf)?;
        done += step;
        lba += step / u64::from(SECTOR_SIZE);
    }
    Ok(())
}

/// `TD_GETGEOMETRY`: fills a 32-byte `struct DriveGeometry`
/// (`devices/trackdisk.h`). Deterministic, as devsoak compares two calls.
fn get_geometry<M: AddressSpace>(unit: &ScsiUnit, mem: &mut M, ioreq: u32) -> i8 {
    let data = mem.read_u32(ioreq + IO_DATA);
    if mem.read_u32(ioreq + IO_LENGTH) < 32 || data == 0 {
        return IOERR_BADLENGTH;
    }
    let g = &unit.geometry;
    let fields = [
        g.sector_size,
        u32::try_from(g.total_sectors).unwrap_or(u32::MAX),
        g.cylinders,
        g.cyl_sectors(),
        g.heads,
        g.track_sectors,
        1, // dg_BufMemType: MEMF_PUBLIC
    ];
    for (i, value) in fields.into_iter().enumerate() {
        mem.write_u32(data + 4 * i as u32, value);
    }
    mem.write_u8(data + 28, 0); // dg_DeviceType: DG_DIRECT_ACCESS
    mem.write_u8(data + 29, u8::from(unit.removable)); // dg_Flags: DGF_REMOVABLE
    mem.write_u16(data + 30, 0);
    finish(mem, ioreq, 32)
}

/// `NSCMD_DEVICEQUERY`: a 16-byte `struct NSDeviceQueryResult`
/// (`devices/newstyle.h`) naming this a trackdisk-type device and its
/// command list.
fn device_query<M: AddressSpace>(mem: &mut M, ioreq: u32) -> i8 {
    let data = mem.read_u32(ioreq + IO_DATA);
    if mem.read_u32(ioreq + IO_LENGTH) < 16 || data == 0 {
        return IOERR_BADLENGTH;
    }
    mem.write_u32(data, 0); // DevQueryFormat
    mem.write_u32(data + 4, 16); // SizeAvailable
    mem.write_u16(data + 8, 5); // DeviceType: NSDEVTYPE_TRACKDISK
    mem.write_u16(data + 10, 0); // DeviceSubType
    mem.write_u32(data + 12, SCSI_DEVICE_BASE + NSD_LIST_OFFSET);
    finish(mem, ioreq, 16)
}

// --- HD_SCSICMD -----------------------------------------------------------

/// A SCSI sense triple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

impl Sense {
    const NONE: Sense = Sense::new(0, 0, 0);
    const fn new(key: u8, asc: u8, ascq: u8) -> Self {
        Self { key, asc, ascq }
    }
    const NO_MEDIA: Sense = Sense::new(2, 0x3A, 0);
    const INVALID_OPCODE: Sense = Sense::new(5, 0x20, 0);
    const LBA_OUT_OF_RANGE: Sense = Sense::new(5, 0x21, 0);
    const INVALID_FIELD: Sense = Sense::new(5, 0x24, 0);
    const WRITE_PROTECTED: Sense = Sense::new(7, 0x27, 0);
    const READ_ERROR: Sense = Sense::new(3, 0x11, 0);
    const WRITE_ERROR: Sense = Sense::new(3, 0x0C, 0);

    /// Fixed-format sense data (SPC `0x70`), 18 bytes.
    fn fixed(self) -> [u8; 18] {
        let mut s = [0u8; 18];
        s[0] = 0x70;
        s[2] = self.key;
        s[7] = 10;
        s[12] = self.asc;
        s[13] = self.ascq;
        s
    }
}

// `struct SCSICmd` field offsets (`devices/scsidisk.h`).
const SC_DATA: u32 = 0;
const SC_LENGTH: u32 = 4;
const SC_ACTUAL: u32 = 8;
const SC_COMMAND: u32 = 12;
const SC_CMDLENGTH: u32 = 16;
const SC_CMDACTUAL: u32 = 18;
const SC_FLAGS: u32 = 20;
const SC_STATUS: u32 = 21;
const SC_SENSEDATA: u32 = 22;
const SC_SENSELENGTH: u32 = 26;
const SC_SENSEACTUAL: u32 = 28;
const SCSICMD_SIZE: u32 = 30;
const SCSIF_AUTOSENSE: u8 = 2;
const SCSIF_OLDAUTOSENSE: u8 = 6;

/// `HD_SCSICMD`: direct SCSI, answered from the image (`scsidisk.doc`
/// says a real scsi.device emulates the same handful of commands for
/// non-SCSI drives). An unsupported opcode is CHECK CONDITION, ILLEGAL
/// REQUEST, INVALID COMMAND OPERATION CODE.
fn scsi_cmd<M: AddressSpace>(
    unit: &mut ScsiUnit,
    mem: &mut M,
    tasks: &mut TaskScheduler,
    ioreq: u32,
) -> i8 {
    let p = mem.read_u32(ioreq + IO_DATA);
    if p == 0 {
        return IOERR_BADADDRESS;
    }
    if mem.read_u32(ioreq + IO_LENGTH) < SCSICMD_SIZE {
        return IOERR_BADLENGTH;
    }
    let cdb_ptr = mem.read_u32(p + SC_COMMAND);
    let cdb_len = mem.read_u16(p + SC_CMDLENGTH);
    if cdb_ptr == 0 || cdb_len == 0 {
        return IOERR_BADADDRESS;
    }
    // A CDB shorter than its opcode's group needs is not a command.
    let needed: u16 = match mem.read_u8(cdb_ptr) >> 5 {
        1 | 2 => 10,
        4 => 16,
        5 => 12,
        _ => 6,
    };
    let short_cdb = cdb_len < needed;
    let mut cdb = [0u8; 16];
    for (i, byte) in cdb
        .iter_mut()
        .enumerate()
        .take(usize::from(cdb_len).min(16))
    {
        *byte = mem.read_u8(cdb_ptr + i as u32);
    }
    let data = mem.read_u32(p + SC_DATA);
    let data_len = mem.read_u32(p + SC_LENGTH);

    let result = if short_cdb {
        Err(Sense::INVALID_FIELD)
    } else {
        run_cdb(unit, mem, tasks, &cdb, data, data_len)
    };
    mem.write_u16(p + SC_CMDACTUAL, cdb_len);
    let flags = mem.read_u8(p + SC_FLAGS);
    match result {
        Ok(moved) => {
            mem.write_u32(p + SC_ACTUAL, moved);
            mem.write_u8(p + SC_STATUS, 0);
            mem.write_u16(p + SC_SENSEACTUAL, 0);
            0
        }
        Err(sense) => {
            unit.last_sense = sense;
            mem.write_u32(p + SC_ACTUAL, 0);
            mem.write_u8(p + SC_STATUS, 2); // CHECK CONDITION
            let sense_ptr = mem.read_u32(p + SC_SENSEDATA);
            let sense_len = usize::from(mem.read_u16(p + SC_SENSELENGTH));
            let wanted = if flags & SCSIF_OLDAUTOSENSE == SCSIF_OLDAUTOSENSE {
                4
            } else if flags & SCSIF_AUTOSENSE != 0 {
                18
            } else {
                0
            };
            let written = wanted.min(sense_len);
            if sense_ptr != 0 {
                for (i, &b) in sense.fixed().iter().take(written).enumerate() {
                    mem.write_u8(sense_ptr + i as u32, b);
                }
            }
            mem.write_u16(
                p + SC_SENSEACTUAL,
                if sense_ptr != 0 { written as u16 } else { 0 },
            );
            HFERR_BADSTATUS
        }
    }
}

/// Copies `bytes` to the command's data buffer, at most its length;
/// returns how many went.
fn put_data<M: AddressSpace>(
    mem: &mut M,
    data: u32,
    data_len: u32,
    bytes: &[u8],
    alloc: u32,
) -> u32 {
    let n = bytes.len().min(alloc as usize).min(data_len as usize);
    if data != 0 {
        for (i, &b) in bytes.iter().take(n).enumerate() {
            mem.write_u8(data + i as u32, b);
        }
    }
    n as u32
}

/// Runs one CDB. `Ok` is the byte count moved; `Err` is CHECK CONDITION's
/// sense.
fn run_cdb<M: AddressSpace>(
    unit: &mut ScsiUnit,
    mem: &mut M,
    tasks: &mut TaskScheduler,
    cdb: &[u8; 16],
    data: u32,
    data_len: u32,
) -> Result<u32, Sense> {
    let total = unit.geometry.total_sectors;
    // With no media in the drive, only the commands that don't touch it
    // answer (SPC: INQUIRY and REQUEST SENSE answer whatever the unit's
    // state, and START STOP UNIT is how it is loaded again); the rest are
    // NOT READY, MEDIUM NOT PRESENT.
    let needs_media = !matches!(cdb[0], 0x03 | 0x12 | 0x1B | 0x16 | 0x17);
    if needs_media && !unit.media_present() {
        return Err(Sense::NO_MEDIA);
    }
    match cdb[0] {
        // START STOP UNIT: LOEJ ejects (START clear) or loads (START set)
        // the media of a removable unit.
        0x1B => {
            if cdb[4] & 0x02 != 0 {
                if !unit.removable {
                    return Err(Sense::INVALID_FIELD);
                }
                let load = cdb[4] & 0x01 != 0;
                unit.set_media(mem, tasks, load);
            }
            Ok(0)
        }
        // TEST UNIT READY, REZERO, SEEK(6), RESERVE, RELEASE, SEND
        // DIAGNOSTIC, FORMAT UNIT, SEEK(10), VERIFY: nothing to do for a
        // disk image.
        0x00 | 0x01 | 0x04 | 0x0B | 0x16 | 0x17 | 0x1D | 0x2B | 0x2F => Ok(0),
        0x35 => unit
            .dev
            .borrow_mut()
            .sync()
            .map(|()| 0)
            .map_err(|_| Sense::WRITE_ERROR),
        0x03 => {
            let sense = std::mem::replace(&mut unit.last_sense, Sense::NONE);
            Ok(put_data(
                mem,
                data,
                data_len,
                &sense.fixed(),
                u32::from(cdb[4]),
            ))
        }
        0x12 => {
            let mut inquiry = [0u8; 36];
            inquiry[1] = if unit.removable { 0x80 } else { 0 }; // RMB
            inquiry[2] = 0x02; // SCSI-2
            inquiry[3] = 0x02; // response data format
            inquiry[4] = 31; // additional length
            inquiry[8..16].copy_from_slice(b"volamos ");
            inquiry[16..32].copy_from_slice(b"disk image      ");
            let version = env!("CARGO_PKG_VERSION").as_bytes();
            let mut revision = *b"    ";
            let n = version.len().min(4);
            revision[..n].copy_from_slice(&version[..n]);
            inquiry[32..36].copy_from_slice(&revision);
            Ok(put_data(mem, data, data_len, &inquiry, u32::from(cdb[4])))
        }
        0x1A => mode_sense(unit, mem, cdb, data, data_len),
        0x25 => {
            // The last LBA stops one short of the 32-bit maximum, so
            // `last + 1` is the same capped `dg_TotalSectors` the geometry
            // reports.
            let last = u32::try_from(total - 1)
                .unwrap_or(u32::MAX - 1)
                .min(u32::MAX - 1);
            let mut out = [0u8; 8];
            out[0..4].copy_from_slice(&last.to_be_bytes());
            out[4..8].copy_from_slice(&SECTOR_SIZE.to_be_bytes());
            Ok(put_data(mem, data, data_len, &out, 8))
        }
        0x9E if cdb[1] & 0x1F == 0x10 => {
            let mut out = [0u8; 32];
            out[0..8].copy_from_slice(&(total - 1).to_be_bytes());
            out[8..12].copy_from_slice(&SECTOR_SIZE.to_be_bytes());
            let alloc = u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]]);
            Ok(put_data(mem, data, data_len, &out, alloc))
        }
        op @ (0x08 | 0x28 | 0x88 | 0x0A | 0x2A | 0x8A) => {
            let (lba, count) = match op {
                0x08 | 0x0A => {
                    let lba =
                        u64::from(cdb[1] & 0x1F) << 16 | u64::from(cdb[2]) << 8 | u64::from(cdb[3]);
                    (lba, if cdb[4] == 0 { 256 } else { u64::from(cdb[4]) })
                }
                0x28 | 0x2A => (
                    u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
                    u64::from(u16::from_be_bytes([cdb[7], cdb[8]])),
                ),
                _ => (
                    u64::from_be_bytes([
                        cdb[2], cdb[3], cdb[4], cdb[5], cdb[6], cdb[7], cdb[8], cdb[9],
                    ]),
                    u64::from(u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]])),
                ),
            };
            let write = matches!(op, 0x0A | 0x2A | 0x8A);
            if write && unit.read_only() {
                return Err(Sense::WRITE_PROTECTED);
            }
            if lba.saturating_add(count) > total {
                return Err(Sense::LBA_OUT_OF_RANGE);
            }
            let bytes = count * u64::from(SECTOR_SIZE);
            if bytes > u64::from(data_len) || (bytes > 0 && data == 0) {
                return Err(Sense::INVALID_FIELD);
            }
            if bytes > 0 && !mem.is_mapped(data, bytes as u32) {
                return Err(Sense::INVALID_FIELD);
            }
            if bytes == 0 {
                return Ok(0);
            }
            let moved = if write {
                write_from_guest(&mut *unit.dev.borrow_mut(), mem, lba, bytes, data)
                    .map_err(|_| Sense::WRITE_ERROR)
            } else {
                read_to_guest(&mut *unit.dev.borrow_mut(), mem, lba, bytes, data)
                    .map_err(|_| Sense::READ_ERROR)
            };
            moved.map(|()| bytes as u32)
        }
        _ => Err(Sense::INVALID_OPCODE),
    }
}

/// `MODE SENSE(6)`: the 4-byte header, one 8-byte block descriptor, then
/// page 3 (format), page 4 (rigid disk geometry) or both (`0x3F`) -- the
/// two pages `scsidisk.doc` says a real scsi.device emulates.
fn mode_sense<M: AddressSpace>(
    unit: &ScsiUnit,
    mem: &mut M,
    cdb: &[u8; 16],
    data: u32,
    data_len: u32,
) -> Result<u32, Sense> {
    let g = &unit.geometry;
    let mut pages: Vec<u8> = Vec::new();
    let page = cdb[2] & 0x3F;
    if page == 0x03 || page == 0x3F {
        let mut p = [0u8; 24];
        p[0] = 0x03;
        p[1] = 0x16;
        p[10..12].copy_from_slice(&(g.track_sectors as u16).to_be_bytes());
        p[12..14].copy_from_slice(&(g.sector_size as u16).to_be_bytes());
        pages.extend_from_slice(&p);
    }
    if page == 0x04 || page == 0x3F {
        let mut p = [0u8; 24];
        p[0] = 0x04;
        p[1] = 0x16;
        p[2..5].copy_from_slice(&g.cylinders.to_be_bytes()[1..]);
        p[5] = g.heads as u8;
        pages.extend_from_slice(&p);
    }
    if pages.is_empty() {
        return Err(Sense::INVALID_FIELD);
    }
    let mut out = vec![0u8; 12];
    out[2] = if unit.read_only() { 0x80 } else { 0 }; // WP
    out[3] = 8; // block descriptor length
    let blocks = u32::try_from(g.total_sectors)
        .unwrap_or(u32::MAX)
        .min(0x00FF_FFFF);
    out[5..8].copy_from_slice(&blocks.to_be_bytes()[1..]);
    out[9..12].copy_from_slice(&SECTOR_SIZE.to_be_bytes()[1..]);
    out.extend_from_slice(&pages);
    out[0] = (out.len() - 1) as u8;
    Ok(put_data(mem, data, data_len, &out, u32::from(cdb[4])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diskimage::MemBlockDevice;
    use crate::memory::FlatMemory;

    const REQ: u32 = 0x100;
    const BUF: u32 = 0x1000;
    const SCSI: u32 = 0x200;
    const CDB: u32 = 0x300;
    const SENSE: u32 = 0x400;

    fn unit(blocks: u64, read_only: bool) -> ScsiUnit {
        let mut device = ScsiDevice::new();
        let mut dev = MemBlockDevice::new(blocks, read_only);
        // A recognisable pattern: block n holds n in every byte.
        for n in 0..blocks {
            dev.write_blocks(n, &[n as u8; 512]).unwrap();
        }
        device.add_unit(0, Box::new(dev), 0x50, "test".to_string(), false);
        device.units.remove(&0).unwrap()
    }

    fn memory() -> FlatMemory {
        FlatMemory::new(0x4_0000)
    }

    thread_local! {
        /// One scheduler per test (each test has its own thread), so the
        /// software interrupts a test queues stay queued across calls.
        static TASKS: std::cell::RefCell<TaskScheduler> =
            std::cell::RefCell::new(TaskScheduler::new(0x1000));
    }

    /// Issues `command` as request `req` and returns how it ended.
    #[allow(clippy::too_many_arguments)]
    fn exec_at(
        unit: &mut ScsiUnit,
        mem: &mut FlatMemory,
        req: u32,
        command: u16,
        length: u32,
        data: u32,
        offset: u32,
        high: u32,
    ) -> Exec {
        mem.write_u16(req + IO_COMMAND_OFFSET, command);
        mem.write_u32(req + IO_LENGTH, length);
        mem.write_u32(req + IO_DATA, data);
        mem.write_u32(req + IO_OFFSET, offset);
        mem.write_u32(req + IO_ACTUAL, high);
        mem.write_u8(req + crate::execlist::LN_TYPE, 1); // NT_MESSAGE: in flight
        TASKS.with(|t| execute(unit, mem, &mut t.borrow_mut(), req))
    }

    /// [`exec_at`] on the main request, as `io_Error` and `io_Actual`.
    fn issue(
        unit: &mut ScsiUnit,
        mem: &mut FlatMemory,
        command: u16,
        length: u32,
        data: u32,
        offset: u32,
        high: u32,
    ) -> (i8, u32) {
        exec_at(unit, mem, REQ, command, length, data, offset, high);
        (
            mem.read_u8(REQ + IO_ERROR_OFFSET) as i8,
            mem.read_u32(REQ + IO_ACTUAL),
        )
    }

    fn removable_unit(blocks: u64) -> ScsiUnit {
        let mut u = unit(blocks, false);
        u.removable = true;
        u
    }

    const REQ2: u32 = 0x180;
    const REQ3: u32 = 0x1C0;
    const INT_A: u32 = 0x600;
    const INT_B: u32 = 0x640;
    const NT_SOFTINT: u8 = 11;
    const NT_REPLYMSG: u8 = 7;

    /// A well-formed `struct Interrupt` at `at`.
    fn interrupt(mem: &mut FlatMemory, at: u32) {
        mem.write_u8(at + 8, 2); // NT_INTERRUPT
        mem.write_u8(at + 9, 0); // ln_Pri
        mem.write_u32(at + 14, 0x700); // is_Data
        mem.write_u32(at + 18, 0x800); // is_Code
    }

    fn type_of(mem: &FlatMemory, at: u32) -> u8 {
        mem.read_u8(at + crate::execlist::LN_TYPE)
    }

    #[test]
    fn a_read_returns_the_blocks_asked_for() {
        let mut u = unit(8, true);
        let mut m = memory();
        let r = issue(&mut u, &mut m, CMD_READ, 1024, BUF, 2 * 512, 0);
        assert_eq!(r, (0, 1024));
        assert_eq!(m.read_u8(BUF), 2);
        assert_eq!(m.read_u8(BUF + 512), 3);
    }

    #[test]
    fn a_write_lands_in_the_image_and_a_read_only_one_refuses_it() {
        let mut writable = unit(8, false);
        let mut m = memory();
        for i in 0..512 {
            m.write_u8(BUF + i, 0xAB);
        }
        assert_eq!(
            issue(&mut writable, &mut m, CMD_WRITE, 512, BUF, 512, 0),
            (0, 512)
        );
        let mut back = [0u8; 512];
        writable.dev.borrow_mut().read_blocks(1, &mut back).unwrap();
        assert_eq!(back, [0xAB; 512]);

        let mut ro = unit(8, true);
        assert_eq!(
            issue(&mut ro, &mut m, CMD_WRITE, 512, BUF, 512, 0),
            (TDERR_WRITEPROT, 0),
            "write protect is checked before the bounds"
        );
        assert_eq!(
            issue(&mut ro, &mut m, TD_FORMAT, 512, BUF, 0, 0).0,
            TDERR_WRITEPROT
        );
    }

    #[test]
    fn bad_lengths_offsets_and_ranges_are_refused_with_nothing_moved() {
        let mut u = unit(8, true);
        let mut m = memory();
        m.write_u8(BUF, 0x77);
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 100, BUF, 0, 0).0,
            IOERR_BADLENGTH
        );
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 512, BUF, 100, 0).0,
            IOERR_BADADDRESS
        );
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 512, BUF, 8 * 512, 0).0,
            IOERR_BADADDRESS
        );
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 1024, BUF, 7 * 512, 0),
            (IOERR_BADADDRESS, 0),
            "a read straddling the end moves nothing"
        );
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 512, 0, 0, 0).0,
            IOERR_BADADDRESS
        );
        assert_eq!(m.read_u8(BUF), 0x77, "the buffer is untouched");
    }

    #[test]
    fn a_zero_length_request_succeeds_without_touching_the_buffer() {
        let mut u = unit(8, true);
        let mut m = memory();
        m.write_u8(BUF, 0x77);
        assert_eq!(issue(&mut u, &mut m, CMD_READ, 0, BUF, 0, 0), (0, 0));
        assert_eq!(m.read_u8(BUF), 0x77);
    }

    #[test]
    fn a_32_bit_command_over_the_4gib_line_is_refused_but_a_64_bit_one_is_not_wrapped() {
        let mut u = unit(8, true);
        let mut m = memory();
        let r = issue(&mut u, &mut m, CMD_READ, 1024, BUF, 0xFFFF_FE00, 0);
        assert_eq!(r.0, IOERR_BADADDRESS, "must not wrap to block 0");
        // 64-bit: the high word is `io_Actual`; far past this 8-block disk.
        assert_eq!(
            issue(&mut u, &mut m, TD_READ64, 512, BUF, 0, 1).0,
            IOERR_BADADDRESS
        );
        assert_eq!(
            issue(&mut u, &mut m, NSCMD_TD_READ64, 512, BUF, 3 * 512, 0),
            (0, 512)
        );
        assert_eq!(m.read_u8(BUF), 3);
    }

    #[test]
    fn seek_checks_the_offset_and_moves_nothing() {
        let mut u = unit(8, true);
        let mut m = memory();
        assert_eq!(issue(&mut u, &mut m, TD_SEEK, 0, 0, 7 * 512, 0), (0, 0));
        assert_eq!(
            issue(&mut u, &mut m, TD_SEEK, 0, 0, 8 * 512, 0).0,
            IOERR_BADADDRESS
        );
    }

    #[test]
    fn housekeeping_commands_succeed_and_report_state() {
        let mut u = unit(8, true);
        let mut m = memory();
        for command in [CMD_UPDATE, CMD_CLEAR, CMD_FLUSH, CMD_RESET] {
            assert_eq!(
                issue(&mut u, &mut m, command, 0, 0, 0, 0),
                (0, 0),
                "{command}"
            );
        }
        assert_eq!(
            issue(&mut u, &mut m, TD_MOTOR, 1, 0, 0, 0),
            (0, 0),
            "was off"
        );
        assert_eq!(
            issue(&mut u, &mut m, TD_MOTOR, 0, 0, 0, 0),
            (0, 1),
            "was on"
        );
        assert_eq!(issue(&mut u, &mut m, TD_CHANGENUM, 0, 0, 0, 0), (0, 1));
        assert_eq!(issue(&mut u, &mut m, TD_CHANGESTATE, 0, 0, 0, 0), (0, 0));
        assert_eq!(issue(&mut u, &mut m, TD_PROTSTATUS, 0, 0, 0, 0), (0, 1));
    }

    #[test]
    fn an_etd_request_with_an_old_change_count_is_refused() {
        let mut u = unit(8, true);
        let mut m = memory();
        // The count starts at 1: 0 is already stale, 1 and above are fine.
        m.write_u32(REQ + IOTD_COUNT, 0);
        assert_eq!(
            issue(&mut u, &mut m, ETD_READ, 512, BUF, 0, 0),
            (TDERR_DISKCHANGED, 0)
        );
        m.write_u32(REQ + IOTD_COUNT, 1);
        assert_eq!(issue(&mut u, &mut m, ETD_READ, 512, BUF, 0, 0), (0, 512));
        u.media.count.set(3);
        m.write_u32(REQ + IOTD_COUNT, 2);
        assert_eq!(
            issue(&mut u, &mut m, ETD_READ, 512, BUF, 0, 0).0,
            TDERR_DISKCHANGED
        );
        m.write_u32(REQ + IOTD_COUNT, 3);
        assert_eq!(issue(&mut u, &mut m, ETD_READ, 512, BUF, 0, 0), (0, 512));
    }

    #[test]
    fn a_disk_with_an_rdb_reports_the_geometry_the_rdb_gives() {
        let mut dev = crate::rdbdisk::fixtures::disk(vec![]);
        let table = crate::rdbdisk::PartitionTable::read(&mut dev)
            .unwrap()
            .unwrap();
        let total = dev.total_blocks();
        let want = table.geometry(total).expect("a geometry in the RDB");
        let mut device = ScsiDevice::new();
        device.add_unit(0, Box::new(dev), 0x50, "test".to_string(), false);
        let mut u = device.units.remove(&0).unwrap();
        let mut m = memory();
        assert_eq!(
            issue(&mut u, &mut m, TD_GETGEOMETRY, 32, BUF, 0, 0),
            (0, 32)
        );
        assert_eq!(m.read_u32(BUF + 4) as u64, total, "total sectors");
        assert_eq!(m.read_u32(BUF + 8), want.cylinders, "the RDB's cylinders");
        assert_eq!(m.read_u32(BUF + 16), want.heads, "the RDB's heads");
        assert_eq!(
            m.read_u32(BUF + 20),
            want.track_sectors,
            "the RDB's sectors per track"
        );
        // A raw image of the same size has the invented translation instead.
        assert_ne!(
            (want.heads, want.track_sectors),
            (16, 63),
            "the test would not tell the two apart"
        );
        let mut raw = unit(total, true);
        assert_eq!(
            issue(&mut raw, &mut m, TD_GETGEOMETRY, 32, BUF, 0, 0),
            (0, 32)
        );
        assert_eq!(m.read_u32(BUF + 16), 16);
        assert_eq!(m.read_u32(BUF + 20), 63);
    }

    #[test]
    fn geometry_is_filled_in_and_the_same_every_time() {
        let mut u = unit(1760, true);
        let mut m = memory();
        assert_eq!(
            issue(&mut u, &mut m, TD_GETGEOMETRY, 32, BUF, 0, 0),
            (0, 32)
        );
        assert_eq!(m.read_u32(BUF), 512, "sector size");
        assert_eq!(m.read_u32(BUF + 4), 1760, "total sectors");
        assert_eq!(m.read_u32(BUF + 8), 80, "cylinders");
        assert_eq!(m.read_u32(BUF + 12), 22, "cylinder sectors");
        assert_eq!(m.read_u32(BUF + 16), 2, "heads");
        assert_eq!(m.read_u32(BUF + 20), 11, "track sectors");
        assert_eq!(
            issue(&mut u, &mut m, TD_GETGEOMETRY, 31, BUF, 0, 0).0,
            IOERR_BADLENGTH
        );
    }

    #[test]
    fn device_query_lists_exactly_the_implemented_commands() {
        let mut u = unit(8, true);
        let mut m = memory();
        install_scsi_device_for_test(&mut m);
        assert_eq!(
            issue(&mut u, &mut m, NSCMD_DEVICEQUERY, 16, BUF, 0, 0),
            (0, 16)
        );
        assert_eq!(m.read_u16(BUF + 8), 5, "NSDEVTYPE_TRACKDISK");
        let list = m.read_u32(BUF + 12);
        let mut listed = Vec::new();
        let mut at = list;
        while m.read_u16(at) != 0 {
            listed.push(m.read_u16(at));
            at += 2;
        }
        assert_eq!(listed, COMMANDS);
        // Listed means implemented; and nothing else in the low and
        // NSD ranges is.
        for command in 0u16..0x120 {
            let implemented = decode(command).is_some();
            assert_eq!(implemented, COMMANDS.contains(&command), "{command:#x}");
        }
        m.write_u32(REQ + IOTD_COUNT, 1);
        for &command in COMMANDS {
            let (error, _) = issue(&mut u, &mut m, command, 0, 0, 0, 0);
            assert_ne!(
                error, IOERR_NOCMD,
                "{command:#x} is listed but not implemented"
            );
        }
        assert_eq!(
            issue(&mut u, &mut m, NSCMD_DEVICEQUERY, 8, BUF, 0, 0).0,
            IOERR_BADLENGTH
        );
    }

    #[test]
    fn unimplemented_commands_answer_nocmd() {
        let mut u = unit(8, true);
        let mut m = memory();
        // CMD_INVALID, TD_RAWREAD, TD_RAWWRITE, TD_GETDRIVETYPE,
        // TD_GETNUMTRACKS, ETD_RAWREAD, and a few strays.
        for command in [0u16, 16, 17, 18, 19, 0x8010, 0x0100, 0x7FFF] {
            assert_eq!(
                issue(&mut u, &mut m, command, 0, 0, 0, 0).0,
                IOERR_NOCMD,
                "{command:#x}"
            );
        }
    }

    fn install_scsi_device_for_test(mem: &mut FlatMemory) {
        let list = 0x2000;
        crate::execlist::init_list_header(mem, list);
        // The base lies below this test memory's 0x4_0000 end.
        install_scsi_device(mem, list);
    }

    // --- Removable media ---

    #[test]
    fn eject_and_insert_flip_the_state_and_count_each_change() {
        let mut u = removable_unit(8);
        let mut m = memory();
        assert_eq!(issue(&mut u, &mut m, TD_CHANGESTATE, 0, 0, 0, 0), (0, 0));
        assert_eq!(issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0).0, 0);
        assert_eq!(
            issue(&mut u, &mut m, TD_CHANGESTATE, 0, 0, 0, 0),
            (0, 1),
            "no disk"
        );
        assert_eq!(issue(&mut u, &mut m, TD_CHANGENUM, 0, 0, 0, 0), (0, 2));
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 512, BUF, 0, 0),
            (TDERR_DISKCHANGED, 0),
            "a read with no disk"
        );
        assert_eq!(issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0).0, 0);
        assert_eq!(
            issue(&mut u, &mut m, TD_CHANGENUM, 0, 0, 0, 0).1,
            2,
            "already out"
        );
        assert_eq!(issue(&mut u, &mut m, TD_EJECT, 0, 0, 0, 0).0, 0);
        assert_eq!(issue(&mut u, &mut m, TD_CHANGESTATE, 0, 0, 0, 0), (0, 0));
        assert_eq!(issue(&mut u, &mut m, TD_CHANGENUM, 0, 0, 0, 0).1, 3);
        assert_eq!(issue(&mut u, &mut m, CMD_READ, 512, BUF, 0, 0), (0, 512));
    }

    #[test]
    fn a_fixed_unit_cannot_be_ejected() {
        let mut u = unit(8, false);
        let mut m = memory();
        assert_eq!(
            issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0).0,
            TDERR_NOTSPECIFIED
        );
        assert_eq!(issue(&mut u, &mut m, TD_CHANGESTATE, 0, 0, 0, 0), (0, 0));
    }

    #[test]
    fn a_media_change_causes_every_change_interrupt_and_the_remove_one() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        interrupt(&mut m, INT_B);
        let kept = exec_at(&mut u, &mut m, REQ, TD_ADDCHANGEINT, 22, INT_A, 0, 0);
        assert_eq!(kept, Exec::Kept, "the request stays with the unit");
        assert_eq!(
            exec_at(&mut u, &mut m, REQ2, TD_REMOVE, 0, INT_B, 0, 0),
            Exec::Done(0)
        );
        assert_eq!(type_of(&m, INT_A), 2, "not yet");
        issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0);
        assert_eq!(type_of(&m, INT_A), NT_SOFTINT, "queued by the eject");
        assert_eq!(type_of(&m, INT_B), NT_SOFTINT, "TD_REMOVE's too");
        assert_ne!(
            type_of(&m, REQ),
            NT_REPLYMSG,
            "the held request isn't replied"
        );
    }

    #[test]
    fn a_bad_change_interrupt_is_refused_when_it_is_added() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        assert_eq!(
            issue(&mut u, &mut m, TD_ADDCHANGEINT, 10, INT_A, 0, 0).0,
            IOERR_BADLENGTH,
            "shorter than a struct Interrupt"
        );
        assert_eq!(
            issue(&mut u, &mut m, TD_ADDCHANGEINT, 22, 0, 0, 0).0,
            IOERR_BADADDRESS
        );
        m.write_u32(INT_A + 18, 0); // is_Code == NULL
        assert_eq!(
            issue(&mut u, &mut m, TD_ADDCHANGEINT, 22, INT_A, 0, 0).0,
            IOERR_BADADDRESS
        );
        assert!(u.change_ints.is_empty());
    }

    #[test]
    fn remchangeint_ends_the_held_request_whether_or_not_it_carries_the_call() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        interrupt(&mut m, INT_B);
        exec_at(&mut u, &mut m, REQ, TD_ADDCHANGEINT, 22, INT_A, 0, 0);
        exec_at(&mut u, &mut m, REQ2, TD_ADDCHANGEINT, 22, INT_B, 0, 0);
        // The same request that added A carries the removal: it completes
        // with the call, and nothing is replied for it here.
        assert_eq!(
            exec_at(&mut u, &mut m, REQ, TD_REMCHANGEINT, 22, INT_A, 0, 0),
            Exec::Done(0)
        );
        assert_ne!(type_of(&m, REQ), NT_REPLYMSG);
        // Another request removes B: the held one is replied.
        assert_eq!(
            exec_at(&mut u, &mut m, REQ3, TD_REMCHANGEINT, 22, INT_B, 0, 0),
            Exec::Done(0)
        );
        assert_eq!(type_of(&m, REQ2), NT_REPLYMSG);
        assert_eq!(m.read_u8(REQ2 + IO_ERROR_OFFSET), 0);
        assert!(u.change_ints.is_empty());
        assert_eq!(
            exec_at(&mut u, &mut m, REQ3, TD_REMCHANGEINT, 22, INT_B, 0, 0),
            Exec::Done(IOERR_BADADDRESS),
            "nothing left to remove"
        );
        issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0);
        assert_eq!(
            type_of(&m, INT_A),
            2,
            "a removed interrupt is no longer caused"
        );
    }

    #[test]
    fn aborting_a_held_change_interrupt_ends_it_with_ioerr_aborted() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        exec_at(&mut u, &mut m, REQ, TD_ADDCHANGEINT, 22, INT_A, 0, 0);
        TASKS.with(|t| abort_kept(&mut u, &mut m, &mut t.borrow_mut(), REQ));
        assert_eq!(type_of(&m, REQ), NT_REPLYMSG);
        assert_eq!(m.read_u8(REQ + IO_ERROR_OFFSET) as i8, IOERR_ABORTED);
        issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0);
        assert_eq!(type_of(&m, INT_A), 2, "and it is no longer caused");
        // A request that was never held: nothing happens.
        TASKS.with(|t| abort_kept(&mut u, &mut m, &mut t.borrow_mut(), REQ3));
    }

    #[test]
    fn cmd_stop_holds_transfers_until_cmd_start_runs_them_in_order() {
        let mut u = unit(8, false);
        let mut m = memory();
        assert_eq!(issue(&mut u, &mut m, CMD_STOP, 0, 0, 0, 0), (0, 0));
        m.write_u8(BUF, 0x77);
        m.write_u8(BUF + 512, 0x77);
        assert_eq!(
            exec_at(&mut u, &mut m, REQ, CMD_READ, 512, BUF, 2 * 512, 0),
            Exec::Kept
        );
        assert_eq!(
            exec_at(&mut u, &mut m, REQ2, CMD_READ, 512, BUF + 512, 5 * 512, 0),
            Exec::Kept
        );
        assert_eq!(m.read_u8(BUF), 0x77, "held, not run");
        assert_eq!(
            exec_at(&mut u, &mut m, REQ3, TD_CHANGENUM, 0, 0, 0, 0),
            Exec::Done(0),
            "housekeeping isn't held"
        );
        assert_eq!(
            exec_at(&mut u, &mut m, REQ3, CMD_START, 0, 0, 0, 0),
            Exec::Done(0)
        );
        assert_eq!((m.read_u8(BUF), m.read_u8(BUF + 512)), (2, 5));
        assert_eq!(
            (type_of(&m, REQ), type_of(&m, REQ2)),
            (NT_REPLYMSG, NT_REPLYMSG)
        );
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 512, BUF, 3 * 512, 0),
            (0, 512),
            "running again"
        );
    }

    #[test]
    fn cmd_flush_aborts_what_cmd_stop_holds_and_leaves_change_interrupts() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        exec_at(&mut u, &mut m, REQ3, TD_ADDCHANGEINT, 22, INT_A, 0, 0);
        issue(&mut u, &mut m, CMD_STOP, 0, 0, 0, 0);
        exec_at(&mut u, &mut m, REQ, CMD_READ, 512, BUF, 0, 0);
        assert_eq!(
            exec_at(&mut u, &mut m, REQ2, CMD_FLUSH, 0, 0, 0, 0),
            Exec::Done(0)
        );
        assert_eq!(m.read_u8(REQ + IO_ERROR_OFFSET) as i8, IOERR_ABORTED);
        assert_eq!(type_of(&m, REQ), NT_REPLYMSG);
        assert_eq!(u.change_ints.len(), 1, "the change interrupt stays");
        assert!(u.held.is_empty());
    }

    #[test]
    fn scsi_commands_see_the_media_going_away() {
        let mut u = removable_unit(8);
        let mut m = memory();
        let tur = [0u8; 6];
        assert_eq!(scsi(&mut u, &mut m, &tur, 0, SCSIF_AUTOSENSE).1, 0);
        // START STOP UNIT with LOEJ and START clear ejects.
        assert_eq!(
            scsi(&mut u, &mut m, &[0x1B, 0, 0, 0, 0x02, 0], 0, 0),
            (0, 0, 0)
        );
        assert!(!u.media_present());
        let (e, status, _) = scsi(&mut u, &mut m, &tur, 0, SCSIF_AUTOSENSE);
        assert_eq!((e, status), (HFERR_BADSTATUS, 2));
        assert_eq!(
            (m.read_u8(SENSE + 2) & 0x0F, m.read_u8(SENSE + 12)),
            (2, 0x3A),
            "NOT READY, MEDIUM NOT PRESENT"
        );
        assert_eq!(
            scsi(&mut u, &mut m, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8, 1).1,
            2
        );
        // INQUIRY still answers, and says removable.
        let (_, status, actual) = scsi(&mut u, &mut m, &[0x12, 0, 0, 0, 36, 0], 36, 1);
        assert_eq!((status, actual, m.read_u8(BUF + 1)), (0, 36, 0x80));
        // LOEJ with START loads it again.
        assert_eq!(scsi(&mut u, &mut m, &[0x1B, 0, 0, 0, 0x03, 0], 0, 0).1, 0);
        assert_eq!(scsi(&mut u, &mut m, &tur, 0, 0).1, 0);
        assert_eq!(u.change_count(), 3, "an eject and an insert");
    }

    #[test]
    fn a_nested_runtimes_eject_reaches_the_parents_unit_and_its_interrupts() {
        // The parent's unit, then a second runtime's view of the same disk
        // (what `Execute("tdeject ...")` runs in).
        let mut parent = ScsiDevice::new();
        parent.add_unit(
            0,
            Box::new(MemBlockDevice::new(8, false)),
            0x50,
            "d".to_string(),
            true,
        );
        let mut child = ScsiDevice::new();
        for disk in parent.shared_disks() {
            child.attach(disk, 0x90);
        }
        let mut m = memory();
        interrupt(&mut m, INT_A);
        let p = parent.units.get_mut(&0).unwrap();
        exec_at(p, &mut m, REQ, TD_ADDCHANGEINT, 22, INT_A, 0, 0);

        // The child ejects; the parent's interrupt has not run yet, but the
        // media state is shared at once.
        let c = child.units.get_mut(&0).unwrap();
        assert_eq!(issue(c, &mut m, TD_EJECT, 1, 0, 0, 0).0, 0);
        assert_eq!(type_of(&m, INT_A), 2, "not caused by the child's runtime");
        let p = parent.units.get_mut(&0).unwrap();
        assert!(!p.media_present(), "the parent's disk is out");
        // The parent's next request on the unit notices and causes it.
        assert_eq!(issue(p, &mut m, TD_CHANGESTATE, 0, 0, 0, 0), (0, 1));
        assert_eq!(type_of(&m, INT_A), NT_SOFTINT);
        assert_eq!(issue(p, &mut m, TD_CHANGENUM, 0, 0, 0, 0).1, 2);
        // And only once per change.
        m.write_u8(INT_A + 8, 2);
        issue(p, &mut m, TD_CHANGESTATE, 0, 0, 0, 0);
        assert_eq!(type_of(&m, INT_A), 2, "no new change, no new interrupt");
    }

    #[test]
    fn td_remove_checks_its_interrupt_and_null_clears_it() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        assert_eq!(issue(&mut u, &mut m, TD_REMOVE, 0, INT_A, 0, 0).0, 0);
        assert_eq!(u.remove_int, INT_A);
        m.write_u32(INT_B + 18, 0); // an Interrupt with is_Code == NULL
        assert_eq!(
            issue(&mut u, &mut m, TD_REMOVE, 0, INT_B, 0, 0).0,
            IOERR_BADADDRESS
        );
        assert_eq!(u.remove_int, INT_A, "a refused one changes nothing");
        assert_eq!(issue(&mut u, &mut m, TD_REMOVE, 0, 0, 0, 0).0, 0);
        assert_eq!(u.remove_int, 0, "NULL clears it");
    }

    #[test]
    fn closing_the_unit_drops_what_clients_left_with_it() {
        let mut u = removable_unit(8);
        let mut m = memory();
        interrupt(&mut m, INT_A);
        exec_at(&mut u, &mut m, REQ, TD_ADDCHANGEINT, 22, INT_A, 0, 0);
        issue(&mut u, &mut m, TD_REMOVE, 0, INT_A, 0, 0);
        issue(&mut u, &mut m, CMD_STOP, 0, 0, 0, 0);
        exec_at(&mut u, &mut m, REQ2, CMD_READ, 512, BUF, 0, 0);
        u.drop_registrations();
        assert!(u.change_ints.is_empty() && u.held.is_empty() && u.remove_int == 0);
        issue(&mut u, &mut m, TD_EJECT, 1, 0, 0, 0);
        assert_eq!(type_of(&m, INT_A), 2, "nothing is caused after the close");
    }

    #[test]
    fn notice_changes_causes_the_interrupts_when_a_nested_run_returns() {
        let mut parent = ScsiDevice::new();
        parent.add_unit(
            0,
            Box::new(MemBlockDevice::new(8, false)),
            0x50,
            "d".to_string(),
            true,
        );
        let mut child = ScsiDevice::new();
        for disk in parent.shared_disks() {
            child.attach(disk, 0x90);
        }
        let mut m = memory();
        interrupt(&mut m, INT_A);
        exec_at(
            parent.units.get_mut(&0).unwrap(),
            &mut m,
            REQ,
            TD_ADDCHANGEINT,
            22,
            INT_A,
            0,
            0,
        );
        issue(
            child.units.get_mut(&0).unwrap(),
            &mut m,
            TD_EJECT,
            1,
            0,
            0,
            0,
        );
        assert_eq!(type_of(&m, INT_A), 2, "still waiting");
        // No request on the parent's unit: only the runtime noticing as
        // `Execute()` returns.
        TASKS.with(|t| parent.notice_changes(&mut m, &mut t.borrow_mut()));
        assert_eq!(type_of(&m, INT_A), NT_SOFTINT);
    }

    #[test]
    fn a_fixed_unit_refuses_loej_and_is_not_removable_in_inquiry_or_geometry() {
        let mut u = unit(8, false);
        let mut m = memory();
        assert_eq!(scsi(&mut u, &mut m, &[0x1B, 0, 0, 0, 0x02, 0], 0, 0).1, 2);
        scsi(&mut u, &mut m, &[0x12, 0, 0, 0, 36, 0], 36, 1);
        assert_eq!(m.read_u8(BUF + 1), 0);
        issue(&mut u, &mut m, TD_GETGEOMETRY, 32, BUF, 0, 0);
        assert_eq!(m.read_u8(BUF + 29), 0, "dg_Flags");
        let mut r = removable_unit(8);
        issue(&mut r, &mut m, TD_GETGEOMETRY, 32, BUF, 0, 0);
        assert_eq!(m.read_u8(BUF + 29), 1, "DGF_REMOVABLE");
    }

    // --- HD_SCSICMD ---

    /// Issues a CDB with an optional data buffer and sense buffer.
    fn scsi(
        unit: &mut ScsiUnit,
        mem: &mut FlatMemory,
        cdb: &[u8],
        len: u32,
        flags: u8,
    ) -> (i8, u8, u32) {
        for (i, &b) in cdb.iter().enumerate() {
            mem.write_u8(CDB + i as u32, b);
        }
        mem.write_u32(SCSI + SC_DATA, BUF);
        mem.write_u32(SCSI + SC_LENGTH, len);
        mem.write_u32(SCSI + SC_COMMAND, CDB);
        mem.write_u16(SCSI + SC_CMDLENGTH, cdb.len() as u16);
        mem.write_u8(SCSI + SC_FLAGS, flags);
        mem.write_u32(SCSI + SC_SENSEDATA, SENSE);
        mem.write_u16(SCSI + SC_SENSELENGTH, 32);
        let (error, _) = issue(unit, mem, HD_SCSICMD, SCSICMD_SIZE, SCSI, 0, 0);
        (
            error,
            mem.read_u8(SCSI + SC_STATUS),
            mem.read_u32(SCSI + SC_ACTUAL),
        )
    }

    #[test]
    fn inquiry_test_unit_ready_and_capacity() {
        let mut u = unit(100, true);
        let mut m = memory();
        assert_eq!(scsi(&mut u, &mut m, &[0; 6], 0, SCSIF_AUTOSENSE), (0, 0, 0));
        let (e, status, actual) = scsi(
            &mut u,
            &mut m,
            &[0x12, 0, 0, 0, 36, 0],
            36,
            SCSIF_AUTOSENSE | 1,
        );
        assert_eq!((e, status, actual), (0, 0, 36));
        assert_eq!(m.read_u8(BUF), 0, "direct access");
        assert_eq!(m.read_u8(BUF + 8), b'v');
        let (_, _, actual) = scsi(&mut u, &mut m, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8, 1);
        assert_eq!(actual, 8);
        assert_eq!(m.read_u32(BUF), 99, "last LBA");
        assert_eq!(m.read_u32(BUF + 4), 512);
        let mut cap16 = [0u8; 16];
        cap16[0] = 0x9E;
        cap16[1] = 0x10;
        cap16[13] = 32;
        let (_, _, actual) = scsi(&mut u, &mut m, &cap16, 32, 1);
        assert_eq!(actual, 32);
        assert_eq!(m.read_u32(BUF + 4), 99);
    }

    #[test]
    fn scsi_read_and_write_match_cmd_read_and_cmd_write() {
        let mut u = unit(8, false);
        let mut m = memory();
        let (e, st, actual) = scsi(&mut u, &mut m, &[0x28, 0, 0, 0, 0, 3, 0, 0, 1, 0], 512, 1);
        assert_eq!((e, st, actual), (0, 0, 512));
        assert_eq!(m.read_u8(BUF), 3, "block 3, as CMD_READ would give");
        for i in 0..512 {
            m.write_u8(BUF + i, 0x5A);
        }
        assert_eq!(
            scsi(&mut u, &mut m, &[0x2A, 0, 0, 0, 0, 4, 0, 0, 1, 0], 512, 0).0,
            0
        );
        let mut back = [0u8; 512];
        u.dev.borrow_mut().read_blocks(4, &mut back).unwrap();
        assert_eq!(back, [0x5A; 512]);
        // READ(6) with a count of 0 is 256 blocks: past this disk's end.
        assert_eq!(scsi(&mut u, &mut m, &[0x08, 0, 0, 0, 0, 0], 512, 1).1, 2);
    }

    #[test]
    fn a_cdb_shorter_than_its_opcode_needs_is_invalid_field() {
        let mut u = unit(8, true);
        let mut m = memory();
        let (e, status, _) = scsi(&mut u, &mut m, &[0x28, 0, 0, 0, 0, 3], 512, SCSIF_AUTOSENSE);
        assert_eq!((e, status), (HFERR_BADSTATUS, 2), "READ(10) in 6 bytes");
        assert_eq!(m.read_u8(SENSE + 12), 0x24, "INVALID FIELD IN CDB");
    }

    #[test]
    fn an_unknown_opcode_is_check_condition_with_autosense() {
        let mut u = unit(8, true);
        let mut m = memory();
        let (e, status, _) = scsi(&mut u, &mut m, &[0xFF, 0, 0, 0, 0, 0], 0, SCSIF_AUTOSENSE);
        assert_eq!((e, status), (HFERR_BADSTATUS, 2));
        assert_eq!(m.read_u16(SCSI + SC_SENSEACTUAL), 18);
        assert_eq!(m.read_u8(SENSE), 0x70);
        assert_eq!(m.read_u8(SENSE + 2) & 0x0F, 5, "ILLEGAL REQUEST");
        assert_eq!(m.read_u8(SENSE + 12), 0x20);
        // Without autosense nothing is written; REQUEST SENSE has it.
        let (_, _, _) = scsi(&mut u, &mut m, &[0xFF, 0, 0, 0, 0, 0], 0, 0);
        assert_eq!(m.read_u16(SCSI + SC_SENSEACTUAL), 0);
        let (_, st, actual) = scsi(&mut u, &mut m, &[0x03, 0, 0, 0, 18, 0], 18, 1);
        assert_eq!((st, actual), (0, 18));
        assert_eq!(m.read_u8(BUF + 2) & 0x0F, 5);
    }

    #[test]
    fn scsi_writes_to_a_read_only_disk_are_data_protect() {
        let mut u = unit(8, true);
        let mut m = memory();
        let (e, status, _) = scsi(
            &mut u,
            &mut m,
            &[0x2A, 0, 0, 0, 0, 0, 0, 0, 1, 0],
            512,
            SCSIF_AUTOSENSE,
        );
        assert_eq!((e, status), (HFERR_BADSTATUS, 2));
        assert_eq!(m.read_u8(SENSE + 2) & 0x0F, 7);
    }

    #[test]
    fn mode_sense_reports_the_geometry_and_write_protect() {
        let mut u = unit(16 * 63 * 10, true);
        let mut m = memory();
        let (e, _, actual) = scsi(&mut u, &mut m, &[0x1A, 0, 0x3F, 0, 255, 0], 255, 1);
        assert_eq!(e, 0);
        assert_eq!(actual, 12 + 24 + 24);
        assert_eq!(m.read_u8(BUF + 2), 0x80, "write protected");
        assert_eq!(m.read_u16(BUF + 12 + 10), 63, "sectors per track");
        assert_eq!(m.read_u16(BUF + 12 + 12), 512, "bytes per sector");
        assert_eq!(m.read_u8(BUF + 36 + 4), 10, "cylinders (low byte)");
        assert_eq!(m.read_u8(BUF + 36 + 5), 16, "heads");
        assert_eq!(
            scsi(&mut u, &mut m, &[0x1A, 0, 0x08, 0, 255, 0], 255, 0).1,
            2
        );
    }

    #[test]
    fn a_host_io_error_is_not_specified_and_a_medium_error() {
        let mut dev = MemBlockDevice::new(8, false);
        dev.fail_io = true;
        let mut device = ScsiDevice::new();
        device.add_unit(0, Box::new(dev), 0x50, "x".to_string(), false);
        let mut u = device.units.remove(&0).unwrap();
        let mut m = memory();
        assert_eq!(
            issue(&mut u, &mut m, CMD_READ, 512, BUF, 0, 0).0,
            TDERR_NOTSPECIFIED
        );
        assert_eq!(
            scsi(
                &mut u,
                &mut m,
                &[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0],
                512,
                SCSIF_AUTOSENSE
            )
            .1,
            2
        );
        assert_eq!(m.read_u8(SENSE + 2) & 0x0F, 3, "MEDIUM ERROR");
    }

    #[test]
    fn unit_numbers_are_handed_out_lowest_free_first() {
        let mut device = ScsiDevice::new();
        assert_eq!(device.next_free_unit(), 0);
        device.add_unit(
            0,
            Box::new(MemBlockDevice::new(1, true)),
            1,
            String::new(),
            false,
        );
        device.add_unit(
            2,
            Box::new(MemBlockDevice::new(1, true)),
            2,
            String::new(),
            false,
        );
        assert_eq!(device.next_free_unit(), 1);
        assert!(device.has_unit(2) && !device.has_unit(1));
    }
}
