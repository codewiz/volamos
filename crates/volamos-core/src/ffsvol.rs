//! A packet-level filesystem service for OFS/FFS volumes (issue #461):
//! one volume of a disk image, served through the `amiga-rdb` (partition
//! table) and `amiga-ffs` (filesystem) crates.
//!
//! Vendored from `m68k-machine`'s `pktvol.rs`, where it is the backend of a
//! DosPacket transport card, and maintained here from now on. What it keeps
//! of that design is the seam: [`PacketBackend::execute`] takes one
//! AmigaDOS packet (an `ACTION_*` and its seven arguments, as the packet
//! carries them) and the guest's memory, which it walks itself for names,
//! buffers and `FileInfoBlock`s, and returns the packet's two results.
//! Nothing here knows how a packet got to it, which is what lets a guest
//! handler process answer the same packets, as the override of this
//! default (see issue #115).
//!
//! Comments below that cite a `§` number refer to sections of the
//! `m68k-machine` protocol document this was written against, which is not
//! part of this repository; each says what the rule is where it matters.
//!
//! # Mounting
//!
//! [`FfsVolume::open`] takes a shared [`BlockDevice`] (the whole image, as
//! `scsi.device` holds it), parses its RDB and picks a partition (the first
//! `DOS\0`-`DOS\7` one, or one named), then hands `amiga-ffs` a
//! partition-relative view of the same device. No `RDSK` in the first 16
//! blocks is not a failure: it is how a bare volume (an ADF, or an HDF with
//! no RDB) is told, and the whole device is the volume. The device is shared
//! with `scsi.device`, so the guest's raw access to the disk and the volume
//! see the same blocks.
//!
//! # Locks and handles
//!
//! One handle table, one monotonic non-zero `u32` counter, shared by locks
//! and open files: a handle of the wrong kind is caught the way an unknown
//! one is, as a lookup miss mapped to error 205, never a table index handed
//! back. Lock `0` is the volume root and is never stored. The host owns the
//! handles; the guest-side `FileLock` structures that carry them in
//! `fl_Key` are the DOS layer's, and the backend never chases a guest
//! pointer to one.
//!
//! # Error mapping
//!
//! [`map_read_error`], [`map_mutate_error`] and [`map_alloc_error`]
//! translate `amiga-ffs`'s typed errors onto AmigaDOS `IoErr()` codes.
//! Volume corruption `amiga-ffs`'s read side already refuses to trust
//! collapses to the closest ordinary code (usually 205, "could not resolve
//! this") rather than inventing a number.
//!
//! # Hostility
//!
//! Every guest pointer (BSTR name, `FileInfoBlock`, `InfoData`, read/write
//! buffer, `DateStamp`) goes through [`GuestMemory`], which checks the whole
//! span is mapped, and never trusts it raw. An unreadable name fails with
//! `ERROR_INVALID_COMPONENT_NAME` (210); an unreadable buffer, FIB,
//! `InfoData` or `DateStamp` with `ERROR_BAD_NUMBER` (115). A BSTR whose
//! declared length runs past what is mapped is clipped to what is there.

use std::collections::HashMap;
use std::io;

use amiga_ffs::{
    AllocError, Allocator, DEFAULT_RESERVED, DateStamp, Entry, EntryKind, Error as FfsError,
    FileChain, FormatError, FormatOptions, MetaUpdate, Metadata, MutateError, Mutator,
    MutatorVolume, RootBlock, ST_ROOT, Variant, Volume, format as ffs_format,
};
use amiga_rdb::{Rdb, RdbError};

use crate::diskimage::SharedBlockDevice;
use crate::memory::AddressSpace;

/// The guest memory a [`PacketBackend`] reads names from and writes results
/// into. Every access names the whole span it wants, and gets `None` or
/// `false` if any of it is not mapped: nothing is read or written then.
pub trait GuestMemory {
    /// Whether all of `addr..addr + len` is mapped.
    fn is_mapped(&self, addr: u32, len: u32) -> bool;
    /// A copy of `addr..addr + len`, or `None` if it is not all mapped.
    fn read_bytes(&self, addr: u32, len: u32) -> Option<Vec<u8>>;
    /// Writes `data` at `addr`, or does nothing and returns `false` if the
    /// span is not all mapped.
    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> bool;
}

impl<M: AddressSpace + ?Sized> GuestMemory for M {
    fn is_mapped(&self, addr: u32, len: u32) -> bool {
        len == 0 || AddressSpace::is_mapped(self, addr, len)
    }

    fn read_bytes(&self, addr: u32, len: u32) -> Option<Vec<u8>> {
        if !GuestMemory::is_mapped(self, addr, len) {
            return None;
        }
        Some(
            (0..len)
                .map(|i| self.read_u8(addr.wrapping_add(i)))
                .collect(),
        )
    }

    fn write_bytes(&mut self, addr: u32, data: &[u8]) -> bool {
        let Ok(len) = u32::try_from(data.len()) else {
            return false;
        };
        if !GuestMemory::is_mapped(self, addr, len) {
            return false;
        }
        for (i, &b) in data.iter().enumerate() {
            self.write_u8(addr.wrapping_add(i as u32), b);
        }
        true
    }
}

/// One filesystem service: it executes a DosPacket for the guest.
pub trait PacketBackend {
    /// Executes one request. `args` are the packet's `dp_Arg1` to `dp_Arg7`,
    /// verbatim; the backend gives each its meaning for `action`, walking
    /// the guest's memory through `mem` for what they point at. Returns
    /// `(res1, res2)`: the packet's `dp_Res1` and `dp_Res2`.
    fn execute(&mut self, action: u32, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32);
}

// ---------------------------------------------------------------------------
// Actions (§5) and DOS booleans
// ---------------------------------------------------------------------------

pub(crate) mod action {
    pub const LOCATE_OBJECT: u32 = 8;
    // 15 per NDK dos/dosextens.h -- 9 is ACTION_RENAME_DISK (an earlier
    // draft of the protocol this came from said 9; a guest stub checked
    // against real dos.library 47.30 caught it).
    pub const FREE_LOCK: u32 = 15;
    pub const COPY_DIR: u32 = 19;
    pub const PARENT: u32 = 29;
    pub const SAME_LOCK: u32 = 40;
    /// `dos/dosextens.h` -- Arg1: `BOOL` (nonzero = inhibit). Flushes and
    /// invalidates every open handle when inhibiting; remounts from the
    /// medium when un-inhibiting.
    pub const INHIBIT: u32 = 31;
    /// `dos/dosextens.h` -- Arg1: volume-name BSTR, Arg2: dostype. Legal
    /// only while `INHIBIT`ed; re-initializes the medium via
    /// `amiga-ffs::format` (QUICK format only).
    pub const FORMAT: u32 = 1020;
    pub const EXAMINE_OBJECT: u32 = 23;
    pub const EXAMINE_NEXT: u32 = 24;
    pub const INFO: u32 = 26;
    pub const DISK_INFO: u32 = 25;
    pub const FINDINPUT: u32 = 1005;
    pub const FINDOUTPUT: u32 = 1006;
    pub const FINDUPDATE: u32 = 1004;
    pub const END: u32 = 1007;
    pub const READ: u32 = 82; // 'R'
    pub const WRITE: u32 = 87; // 'W'
    pub const SEEK: u32 = 1008;
    pub const SET_FILE_SIZE: u32 = 1022;
    pub const CREATE_DIR: u32 = 22;
    pub const DELETE_OBJECT: u32 = 16;
    pub const RENAME_OBJECT: u32 = 17;
    pub const SET_PROTECT: u32 = 21;
    pub const SET_COMMENT: u32 = 28;
    pub const SET_DATE: u32 = 34;
    /// `ACTION_SET_OWNER`: Arg2 the directory lock, Arg3 the name (a BSTR),
    /// Arg4 the owner, user id over group id.
    pub const SET_OWNER: u32 = 1036;
    /// `dos/dosextens.h`'s `ACTION_RENAME_DISK`: Arg1 is the new volume name
    /// (a BSTR), what `Relabel()` sends.
    pub const RENAME_DISK: u32 = 9;
    pub const IS_FILESYSTEM: u32 = 1027;
    pub const FLUSH: u32 = 27;
    /// `ACTION_MAKE_LINK`: Arg1 the directory lock, Arg2 the new name (a
    /// BSTR), Arg3 what it links to -- a lock for a hard link, the address
    /// of a NUL-terminated path for a soft one -- and Arg4 `LINK_HARD` (0)
    /// or `LINK_SOFT` (1).
    pub const MAKE_LINK: u32 = 1021;
    /// `ACTION_READ_LINK`: Arg1 the directory lock, Arg2 the address of the
    /// NUL-terminated path of a soft link, Arg3 the buffer, Arg4 its size.
    /// Res1 is the length of the path stored, `-1` for an error, `-2` for a
    /// buffer too small.
    pub const READ_LINK: u32 = 1024;
}

/// `dp_Res1`'s boolean convention.
pub(crate) const DOSTRUE: u32 = 0xFFFF_FFFF;
pub(crate) const DOSFALSE: u32 = 0;
/// `Read`/`Write`'s error convention for `RES1`: not a count.
pub(crate) const READ_WRITE_ERROR: u32 = 0xFFFF_FFFF;

/// `RES2` error codes, §6. Named for the AmigaDOS constant they carry.
pub(crate) mod err {
    pub const OBJECT_IN_USE: u32 = 202;
    pub const SEEK_ERROR: u32 = 219;
    pub const DELETE_PROTECTED: u32 = 222;
    pub const OBJECT_EXISTS: u32 = 203;
    pub const DIR_NOT_FOUND: u32 = 204;
    pub const OBJECT_NOT_FOUND: u32 = 205;
    pub const ACTION_NOT_KNOWN: u32 = 209;
    pub const INVALID_COMPONENT_NAME: u32 = 210;
    pub const OBJECT_WRONG_TYPE: u32 = 212;
    pub const NOT_VALIDATED: u32 = 213;
    pub const WRITE_PROTECTED: u32 = 214;
    pub const DIRECTORY_NOT_EMPTY: u32 = 216;
    pub const DISK_FULL: u32 = 221;
    pub const WRITE_PROTECTED_FILE: u32 = 223;
    pub const NOT_A_DOS_DISK: u32 = 225;
    pub const NO_MORE_ENTRIES: u32 = 232;
    pub const TOO_MANY_LEVELS: u32 = 217;
    pub const LINE_TOO_LONG: u32 = 120;
    /// §7's "115-class refusal for buffers" -- an unreadable buffer, FIB,
    /// `InfoData` or `DateStamp` pointer. Not in §6's mandatory table
    /// (which is about filesystem semantics, not hostile pointers), but
    /// named explicitly by §7's own wording.
    pub const BAD_NUMBER: u32 = 115;
}

/// How many soft links one lookup follows before giving up.
const MAX_LINK_DEPTH: u32 = 16;

const FIB_SIZE: u32 = 260;
const INFO_DATA_SIZE: u32 = 36;
/// `dos/dos.h` `ID_WRITE_PROTECTED` / `ID_VALIDATED` -- `id_DiskState`.
const ID_WRITE_PROTECTED: u32 = 80;
const ID_VALIDATED: u32 = 82;

// ---------------------------------------------------------------------------
// Medium: the one BlockSource/BlockSink adapter this needs
// ---------------------------------------------------------------------------

/// A run of blocks of the shared disk, as both `amiga-rdb` and `amiga-ffs`
/// see a disk. Their `BlockSource`/`BlockSink` traits have the same shape and
/// are different traits, so one type implements both. The run is the whole
/// disk while the RDB is read, and the partition afterwards.
struct Medium {
    dev: SharedBlockDevice,
    base_lba: u64,
    len_blocks: u64,
}

impl Medium {
    fn abs(&self, lba: u64) -> io::Result<u64> {
        if lba >= self.len_blocks {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "lba out of range",
            ));
        }
        self.base_lba
            .checked_add(lba)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "lba overflow"))
    }

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        let abs = self.abs(lba)?;
        self.dev.borrow_mut().read_blocks(abs, buf)
    }

    fn write(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
        let abs = self.abs(lba)?;
        let mut dev = self.dev.borrow_mut();
        if dev.read_only() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the disk is write-protected",
            ));
        }
        dev.write_blocks(abs, buf)
    }
}

impl amiga_rdb::BlockSource for Medium {
    type Error = io::Error;
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }
    fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read(lba, buf)
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.len_blocks)
    }
}

impl amiga_ffs::BlockSource for Medium {
    type Error = io::Error;
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }
    fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read(lba, buf)
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.len_blocks)
    }
}

impl amiga_ffs::BlockSink for Medium {
    type Error = io::Error;
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }
    fn write_block(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
        self.write(lba, buf)
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.len_blocks)
    }
}

/// The only block size the disk layer offers, as on every Amiga disk.
const BLOCK_SIZE: usize = crate::diskimage::SECTOR_SIZE as usize;

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

/// Everything [`FfsVolume::open`] can refuse.
#[derive(Debug)]
pub enum OpenError {
    Io(io::Error),
    Rdb(RdbError<io::Error>),
    Ffs(FfsError<io::Error>),
    Mutate(MutateError<io::Error>),
    Alloc(AllocError<io::Error>),
    /// The RDB has no partition `amiga-ffs` recognises as `DOS\0`-`DOS\7`.
    NoFilesystemPartition,
    /// `partition_name` named a drive this RDB does not have.
    PartitionNotFound(String),
}

impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Rdb(e) => write!(f, "{e}"),
            Self::Ffs(e) => write!(f, "{e}"),
            Self::Mutate(e) => write!(f, "{e}"),
            Self::Alloc(e) => write!(f, "{e}"),
            Self::NoFilesystemPartition => {
                write!(f, "no DOS\\0-DOS\\7 partition found in the RDB")
            }
            Self::PartitionNotFound(name) => {
                write!(f, "no partition named {name:?} in the RDB")
            }
        }
    }
}

impl std::error::Error for OpenError {}

// ---------------------------------------------------------------------------
// Handles (§4)
// ---------------------------------------------------------------------------

enum Handle {
    /// A lock's target: the header block of the directory or file it
    /// names. Never stored for lock 0 -- see this module's doc comment.
    Lock(u64),
    File(OpenFile),
}

struct OpenFile {
    /// The directory this file's entry lives in -- needed because
    /// `amiga_ffs::Mutator`'s write/truncate API is keyed by
    /// `(parent, name)`, not by header block.
    parent_lba: u64,
    name: Vec<u8>,
    /// The file's own header block -- enough for reads, which only need
    /// `Volume::file_chain`.
    header_lba: u64,
    position: u64,
    /// The file's block chain, once a `Read` or `Seek` has walked it, so
    /// that reading a file in small pieces does not walk every extension
    /// block again for each one. Dropped from every handle on the file
    /// when a `Write` or `SetFileSize` changes it
    /// ([`FfsVolume::forget_chains`]).
    chain: Option<FileChain>,
}

// ---------------------------------------------------------------------------
// FfsVolume
// ---------------------------------------------------------------------------

enum Backing {
    ReadOnly {
        vol: Volume<Medium>,
        alloc: Allocator<io::Error>,
    },
    Writable(Mutator<Medium>),
}

/// One FFS/OFS volume served out of an `.hdf` image, implementing
/// [`PacketBackend`] over `amiga-rdb` + `amiga-ffs`. See this module's
/// doc comment.
pub struct FfsVolume {
    backing: Backing,
    /// The name the volume is mounted under, which a soft link may spell
    /// out (`DH0:Tools/foo` on `DH0:`); its label is accepted too.
    mount_name: String,
    handles: HashMap<u32, Handle>,
    /// The entries of a directory as `ACTION_EXAMINE_OBJECT` found them,
    /// keyed by the lock examined (`0` for the root), which `EXAMINE_NEXT`
    /// steps through: a file deleted mid-scan neither shifts the entries
    /// after it nor ends the scan early, as it would if the directory were
    /// read again for each call.
    dir_snapshots: HashMap<u32, Vec<Entry>>,
    next_handle: u32,
    writable: bool,
    /// The shared disk, kept so `INHIBIT FALSE` can build a fresh [`Medium`]
    /// and remount from scratch (`amiga-ffs` caches the variant, root and
    /// bitmap at open time, and `ACTION_FORMAT` may change the variant, so a
    /// full remount is the only correct move).
    dev: SharedBlockDevice,
    /// The partition's start block within the image file (0 for a bare
    /// RDB-less volume), captured at open time -- `ACTION_FORMAT` never
    /// moves or resizes the partition, only reinitializes what is inside
    /// it, so this stays valid across a format/remount cycle.
    base_lba: u64,
    /// Blocks in the partition (the filesystem's own extent) -- the
    /// `block_count` a remount and a reformat both need.
    len_blocks: u64,
    /// Blocks reserved at the front, from the RDB's `de_Reserved` (or
    /// [`DEFAULT_RESERVED`] for a bare volume) -- carried across
    /// format/remount exactly like `len_blocks`.
    reserved: u64,
    /// Set by `ACTION_INHIBIT(TRUE)`, cleared by a successful
    /// `ACTION_INHIBIT(FALSE)`. While set, every action except
    /// `INHIBIT`, `FORMAT`, `IS_FILESYSTEM` and `DISK_INFO` refuses with
    /// `ERROR_NOT_A_DOS_DISK` (225) -- see the module doc.
    inhibited: bool,
}

/// [`FfsVolume::volume`]'s return type: 0.3.0's `MutatorVolume`
/// deliberately narrows what a live mutation session exposes (see its
/// own doc comment -- reaching the session's `Volume` directly while a
/// `Mutator` borrow is live would let `resize`/`repair` invalidate the
/// allocator's cached bitmap out from under it). This enum unifies that
/// narrowed view with the read-only path's plain `&mut Volume` so every
/// call site here stays unchanged -- one forwarding match per method,
/// covering exactly the methods this file calls, not `Volume`'s whole
/// surface.
enum AnyVolume<'a> {
    Ro(&'a mut Volume<Medium>),
    Mutator(MutatorVolume<'a, Medium>),
}

impl<'a> AnyVolume<'a> {
    fn lookup(&mut self, dir_lba: u64, name: &[u8]) -> Result<Option<Entry>, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.lookup(dir_lba, name),
            Self::Mutator(v) => v.lookup(dir_lba, name),
        }
    }
    fn read_dir(&mut self, dir_lba: u64) -> Result<Vec<Entry>, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.read_dir(dir_lba),
            Self::Mutator(v) => v.read_dir(dir_lba),
        }
    }
    fn entry_at(&mut self, lba: u64) -> Result<Entry, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.entry_at(lba),
            Self::Mutator(v) => v.entry_at(lba),
        }
    }
    fn resolve_link(&mut self, entry: &Entry) -> Result<Entry, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.resolve_link(entry),
            Self::Mutator(v) => v.resolve_link(entry),
        }
    }
    fn read_softlink(&mut self, lba: u64) -> Result<Vec<u8>, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.read_softlink(lba),
            Self::Mutator(v) => v.read_softlink(lba),
        }
    }
    fn file_chain(&mut self, header_lba: u64) -> Result<FileChain, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.file_chain(header_lba),
            Self::Mutator(v) => v.file_chain(header_lba),
        }
    }
    fn read_range(
        &mut self,
        chain: &FileChain,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.read_range(chain, offset, buf),
            Self::Mutator(v) => v.read_range(chain, offset, buf),
        }
    }
    fn comment(&mut self, entry: &Entry) -> Result<Vec<u8>, FfsError<io::Error>> {
        match self {
            Self::Ro(v) => v.comment(entry),
            Self::Mutator(v) => v.comment(entry),
        }
    }
    fn root(&self) -> &RootBlock {
        match self {
            Self::Ro(v) => v.root(),
            Self::Mutator(v) => v.root(),
        }
    }
    fn root_lba(&self) -> u64 {
        match self {
            Self::Ro(v) => v.root_lba(),
            Self::Mutator(v) => v.root_lba(),
        }
    }
    fn block_size(&self) -> usize {
        match self {
            Self::Ro(v) => v.block_size(),
            Self::Mutator(v) => v.block_size(),
        }
    }
    fn block_count(&self) -> u64 {
        match self {
            Self::Ro(v) => v.block_count(),
            Self::Mutator(v) => v.block_count(),
        }
    }
    fn variant(&self) -> Variant {
        match self {
            Self::Ro(v) => v.variant(),
            Self::Mutator(v) => v.variant(),
        }
    }
}

impl FfsVolume {
    /// Mounts one volume of the disk `dev`. `writable` is a request: a disk
    /// that is itself write-protected is mounted read-only whatever it says.
    ///
    /// `partition_name` selects a drive by `pb_DriveName` when the image
    /// has more than one filesystem partition, without regard to case, as
    /// AmigaDOS matches device names; `None` takes the first one
    /// `amiga-ffs` recognises (`DOS\0`-`DOS\7`) in on-disk chain order. An
    /// image with no `RDSK` block at all ([`RdbError::NoRdsk`]) is mounted
    /// as a bare volume from block 0 -- see this module's doc comment.
    pub fn open(
        dev: SharedBlockDevice,
        writable: bool,
        partition_name: Option<&str>,
    ) -> Result<Self, OpenError> {
        let writable = writable && !dev.borrow().read_only();
        let total_blocks = dev.borrow().total_blocks();
        let mut medium = Medium {
            dev: dev.clone(),
            base_lba: 0,
            len_blocks: total_blocks,
        };

        let (base_lba, len_blocks, expect, reserved) = match Rdb::parse(&mut medium) {
            Ok(rdb) => {
                let chosen = match partition_name {
                    Some(name) => rdb
                        .partitions
                        .iter()
                        .find(|p| p.name.eq_ignore_ascii_case(name))
                        .ok_or_else(|| OpenError::PartitionNotFound(name.to_string()))?,
                    None => rdb
                        .partitions
                        .iter()
                        .find(|p| Variant::from_dostype(p.dos_type).is_some())
                        .ok_or(OpenError::NoFilesystemPartition)?,
                };
                // envec longword 6 is `de_Reserved` (`devices/hardblocks.h`'s
                // `DosEnvec`: table_size, size_block, sec_org, surfaces,
                // sectors_per_block, blocks_per_track, reserved, ...).
                // `amiga-rdb` only keeps the raw table, so index it; a table
                // too short to reach it reads as "not present".
                let reserved = chosen
                    .envec_raw
                    .get(6)
                    .map(|&r| r as u64)
                    .unwrap_or(DEFAULT_RESERVED);
                (
                    chosen.start_lba,
                    chosen.block_len,
                    Variant::from_dostype(chosen.dos_type),
                    reserved,
                )
            }
            Err(RdbError::NoRdsk) => (0, total_blocks, None, DEFAULT_RESERVED),
            Err(e) => return Err(OpenError::Rdb(e)),
        };

        medium.base_lba = base_lba;
        medium.len_blocks = len_blocks;

        let mut vol =
            Volume::open_with(medium, expect, len_blocks, reserved).map_err(OpenError::Ffs)?;

        let backing = if writable {
            Backing::Writable(Mutator::open(vol).map_err(OpenError::Mutate)?)
        } else {
            let alloc = Allocator::load(&mut vol).map_err(OpenError::Alloc)?;
            Backing::ReadOnly { vol, alloc }
        };

        Ok(Self {
            backing,
            handles: HashMap::new(),
            dir_snapshots: HashMap::new(),
            mount_name: String::new(),
            next_handle: 1,
            writable,
            dev,
            base_lba,
            len_blocks,
            reserved,
            inhibited: false,
        })
    }

    /// The path from the root to the object lock `handle` names, as the
    /// names on disk spell it (`a/b/c`; empty for the root). `None` for a
    /// handle that is not a lock.
    pub fn lock_path(&mut self, handle: u32) -> Option<Vec<u8>> {
        let mut lba = self.resolve_lock(handle)?;
        let root = self.volume().root_lba();
        let mut parts: Vec<Vec<u8>> = Vec::new();
        while lba != root {
            let entry = self.volume().entry_at(lba).ok()?;
            parts.push(entry.name.clone());
            lba = entry.parent as u64;
            if parts.len() > 256 {
                return None;
            }
        }
        parts.reverse();
        Some(parts.join(&b'/'))
    }

    /// Whether the volume accepts writes.
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// The volume's name, as the root block gives it.
    pub fn name(&mut self) -> Vec<u8> {
        self.volume().root().name.clone()
    }

    fn open_medium(&self) -> Medium {
        Medium {
            dev: self.dev.clone(),
            base_lba: self.base_lba,
            len_blocks: self.len_blocks,
        }
    }

    fn remount(&mut self) -> Result<(), u32> {
        let medium = self.open_medium();
        let mut vol = Volume::open_with(medium, None, self.len_blocks, self.reserved)
            .map_err(|e| map_read_error(&e))?;
        self.backing = if self.writable {
            Backing::Writable(Mutator::open(vol).map_err(|e| map_mutate_error(&e))?)
        } else {
            let alloc = Allocator::load(&mut vol).map_err(|e| map_alloc_error(&e))?;
            Backing::ReadOnly { vol, alloc }
        };
        self.handles.clear();
        self.dir_snapshots.clear();
        Ok(())
    }

    fn volume(&mut self) -> AnyVolume<'_> {
        match &mut self.backing {
            Backing::ReadOnly { vol, .. } => AnyVolume::Ro(vol),
            Backing::Writable(m) => AnyVolume::Mutator(m.volume()),
        }
    }

    fn mutator_mut(&mut self) -> Option<&mut Mutator<Medium>> {
        match &mut self.backing {
            Backing::Writable(m) => Some(m),
            Backing::ReadOnly { .. } => None,
        }
    }

    fn blocks_used(&self) -> u64 {
        match &self.backing {
            Backing::ReadOnly { alloc, .. } => alloc.blocks_used(),
            Backing::Writable(m) => m.allocator().blocks_used(),
        }
    }

    fn alloc_handle(&mut self, h: Handle) -> u32 {
        let id = self.next_handle;
        self.next_handle = self.next_handle.saturating_add(1);
        self.handles.insert(id, h);
        id
    }

    /// Resolve a wire lock value to the header block it names -- `0` is
    /// the volume root, never stored in the table; anything else is a
    /// `Handle::Lock` lookup. `None` for an unknown handle or one that
    /// names a file, not a lock -- both are "unknown handle" per §7.
    fn resolve_lock(&mut self, handle: u32) -> Option<u64> {
        if handle == 0 {
            return Some(self.volume().root_lba());
        }
        match self.handles.get(&handle) {
            Some(Handle::Lock(lba)) => Some(*lba),
            _ => None,
        }
    }

    /// A new lock naming `lba`. The root gets a real handle like any other
    /// object, so a lock on it is never confused with `0`, which as an
    /// argument means "the root" and as a result means failure (or, for
    /// `ACTION_PARENT`, "no parent").
    fn dup_lock(&mut self, lba: u64) -> u32 {
        self.alloc_handle(Handle::Lock(lba))
    }

    /// Walks `path` from the directory `start` and returns the header block
    /// it names, which may be the root. AmigaDOS path syntax: a leading `:`
    /// is the volume root; an empty component other than a trailing one is
    /// a hop to the parent (`/` is the parent, `a//b` is `b` beside `a`).
    ///
    /// Links are followed, the last component included: a hard link is the
    /// object it names, and a soft link is its stored path, read again from
    /// the link's directory (relative), the volume's root (`:path`) or, if it
    /// is spelled with this volume's own name or label, the root. A path on
    /// another volume or an assign can't be followed from here and is "object
    /// not found"; a chain of more than [`MAX_LINK_DEPTH`] soft links is
    /// "too many levels" (so a loop ends).
    fn walk(&mut self, start: u64, path: &[u8]) -> Result<u64, u32> {
        self.walk_at(start, path, 0)
    }

    fn walk_at(&mut self, start: u64, path: &[u8], depth: u32) -> Result<u64, u32> {
        if depth > MAX_LINK_DEPTH {
            return Err(err::TOO_MANY_LEVELS);
        }
        let (mut here, path) = match path.strip_prefix(b":") {
            Some(rest) => (self.volume().root_lba(), rest),
            None => (start, path),
        };
        let segments: Vec<&[u8]> = path.split(|&c| c == b'/').collect();
        for (i, seg) in segments.iter().enumerate() {
            if seg.is_empty() {
                if i + 1 == segments.len() {
                    break;
                }
                here = self.parent_of(here)?;
                continue;
            }
            let entry = match self.volume().lookup(here, seg) {
                Ok(Some(e)) => e,
                Ok(None) => return Err(err::OBJECT_NOT_FOUND),
                Err(e) => return Err(map_read_error(&e)),
            };
            match entry.kind {
                EntryKind::SoftLink => {
                    let target = self
                        .volume()
                        .read_softlink(entry.lba)
                        .map_err(|e| map_read_error(&e))?;
                    let mut full = target;
                    let rest = segments[i + 1..].join(&b'/');
                    if !rest.is_empty() {
                        if !matches!(full.last(), None | Some(b'/' | b':')) {
                            full.push(b'/');
                        }
                        full.extend_from_slice(&rest);
                    }
                    return self.walk_soft(here, &full, depth + 1);
                }
                EntryKind::LinkFile | EntryKind::LinkDir => {
                    here = self
                        .volume()
                        .resolve_link(&entry)
                        .map_err(|e| map_read_error(&e))?
                        .lba;
                }
                _ => here = entry.lba,
            }
            // Only the last component may be a file.
            if i + 1 < segments.len()
                && segments[i + 1..].iter().any(|s| !s.is_empty())
                && !self.is_dir(here)?
            {
                return Err(err::OBJECT_WRONG_TYPE);
            }
        }
        Ok(here)
    }

    /// `leaf` in `parent`, with a link replaced by the file or directory it
    /// names: the entry, and the directory and name it is really kept under
    /// (a handle writes by those). `None` for no such entry; an error for a
    /// link that leads nowhere.
    #[allow(clippy::type_complexity)]
    fn lookup_followed(
        &mut self,
        parent: u64,
        leaf: Vec<u8>,
    ) -> Result<(u64, Vec<u8>, Option<Entry>), u32> {
        let entry = match self.volume().lookup(parent, &leaf) {
            Ok(Some(e)) => e,
            Ok(None) => return Ok((parent, leaf, None)),
            Err(e) => return Err(map_read_error(&e)),
        };
        let real = match entry.kind {
            EntryKind::SoftLink => {
                let target = self
                    .volume()
                    .read_softlink(entry.lba)
                    .map_err(|e| map_read_error(&e))?;
                let lba = self.walk_soft(parent, &target, 1)?;
                if lba == self.volume().root_lba() {
                    return Err(err::OBJECT_WRONG_TYPE);
                }
                self.volume()
                    .entry_at(lba)
                    .map_err(|e| map_read_error(&e))?
            }
            EntryKind::LinkFile | EntryKind::LinkDir => self
                .volume()
                .resolve_link(&entry)
                .map_err(|e| map_read_error(&e))?,
            _ => entry,
        };
        Ok((real.parent as u64, real.name.clone(), Some(real)))
    }

    /// A soft link's stored path, followed from `dir`, the directory the
    /// link is in.
    fn walk_soft(&mut self, dir: u64, path: &[u8], depth: u32) -> Result<u64, u32> {
        let Some(colon) = path.iter().position(|&c| c == b':') else {
            return self.walk_at(dir, path, depth);
        };
        let volume = &path[..colon];
        let own = volume.is_empty()
            || volume.eq_ignore_ascii_case(self.mount_name.as_bytes())
            || volume.eq_ignore_ascii_case(&self.volume().root().name);
        if !own {
            return Err(err::OBJECT_NOT_FOUND);
        }
        self.walk_at(dir, &path[colon..], depth)
    }

    /// Whether a lock or an open file holds the object at `lba`: it is then
    /// neither deleted nor renamed (`ERROR_OBJECT_IN_USE`).
    fn in_use(&self, lba: u64) -> bool {
        self.handles.values().any(|h| match h {
            Handle::Lock(l) => *l == lba,
            Handle::File(f) => f.header_lba == lba,
        })
    }

    /// The directory above `lba`; the root has none.
    fn parent_of(&mut self, lba: u64) -> Result<u64, u32> {
        if lba == self.volume().root_lba() {
            return Err(err::OBJECT_NOT_FOUND);
        }
        match self.volume().entry_at(lba) {
            Ok(e) => Ok(e.parent as u64),
            Err(e) => Err(map_read_error(&e)),
        }
    }

    fn is_dir(&mut self, lba: u64) -> Result<bool, u32> {
        if lba == self.volume().root_lba() {
            return Ok(true);
        }
        match self.volume().entry_at(lba) {
            Ok(e) => Ok(e.kind.is_directory()),
            Err(e) => Err(map_read_error(&e)),
        }
    }

    /// Splits `path` into the directory holding its last component and that
    /// component's name, which is what `amiga_ffs::Mutator`'s
    /// `(parent, name)`-keyed API needs. The directory part is walked with
    /// [`Self::walk`], so a leading `/` or `:` and a `//` mean what they do
    /// in a lookup.
    fn split_parent(&mut self, dir_lba: u64, path: &[u8]) -> Result<(u64, Vec<u8>), u32> {
        let trimmed = path.strip_suffix(b"/").unwrap_or(path);
        let (dir_part, leaf) = match trimmed.iter().rposition(|&c| c == b'/' || c == b':') {
            Some(i) => (&trimmed[..=i], &trimmed[i + 1..]),
            None => (&trimmed[..0], trimmed),
        };
        if leaf.is_empty() {
            return Err(err::INVALID_COMPONENT_NAME);
        }
        let dir = self.walk(dir_lba, dir_part).map_err(|e| {
            if e == err::OBJECT_NOT_FOUND {
                err::DIR_NOT_FOUND
            } else {
                e
            }
        })?;
        if !self.is_dir(dir)? {
            return Err(err::OBJECT_WRONG_TYPE);
        }
        Ok((dir, leaf.to_vec()))
    }

    /// Blocks an entry occupies, for `fib_NumBlocks`: the header alone
    /// for a directory or the root (this crate does not track a
    /// directory's own data-block usage beyond that), or a file's data
    /// blocks, extension blocks and header.
    ///
    /// A file's count is worked out from its length, not by walking its
    /// chain, which for a directory listing would read every extension
    /// block of every file in it. The layout fixes it: a data block holds a
    /// whole block of the file under FFS and 24 bytes less under OFS (the
    /// OFS data-block header), the file header holds as many data-block
    /// pointers as a directory has hash slots (72 at 512 bytes), and each
    /// extension block holds that many more.
    fn count_blocks(&mut self, byte_size: u32, is_dir: bool) -> u32 {
        if is_dir {
            return 1;
        }
        let vol = self.volume();
        let block_size = vol.block_size();
        let per_block = if vol.variant().is_ffs() {
            block_size
        } else {
            block_size - 24
        } as u32;
        let data = byte_size.div_ceil(per_block);
        let extensions = data.saturating_sub(1) / amiga_ffs::hash_table_size(block_size);
        data + extensions + 1
    }
}

/// A volume name the disk can carry: 1 to 30 bytes (the root block's name
/// field), and no `:` or `/`, which would make `Name:` ambiguous as a path.
fn valid_volume_name(name: &[u8]) -> bool {
    (1..=30).contains(&name.len()) && !name.iter().any(|&b| b == b':' || b == b'/')
}

// ---------------------------------------------------------------------------
// Error mapping (§6)
// ---------------------------------------------------------------------------

/// Map `amiga_ffs::read::Error` onto §6's `RES2` codes.
///
/// The arms §6 requires: `NameTooLong` -> 210 (an invalid name was
/// offered for lookup), `NotADirectory`/`NotHeader` -> 212 (a lock or
/// path component that is not what the caller needed it to be),
/// `UnknownDosType`/`VariantMismatch`/`BadBlockSize` -> 225 (not a DOS
/// disk this crate can read). Everything else is structural volume
/// damage this crate's read side already refuses to trust on its own
/// terms (`Checksum`, `ChainCycle`, `ChainTooLong`, `WrongBlockType`,
/// `OwnKeyMismatch`, `BlockOwnerMismatch`, `DataPointerCount`,
/// `DataPointerHole`, `FileSizeMismatch`, `DataBlockSequence`,
/// `DataBlockSize`, `NotALink`, `LinkTargetMissing`,
/// `DircacheRecordOverflow`, `LbaOutOfRange`, `WrongSecondaryType`,
/// `UnknownSecondaryType`, `VolumeTooSmall`, `UnknownBlockCount`,
/// `SoftLinkNotResolved`) or a transport failure (`Io`) -- none of these
/// have a dedicated code in §6's table, so they collapse to 205 (could
/// not resolve the object), the closest available meaning: a correctly
/// written volume never produces them, and a damaged one refusing to
/// resolve the request it was asked for is honest.
fn map_read_error<E>(e: &FfsError<E>) -> u32 {
    use amiga_ffs::Error::*;
    match e {
        NotADirectory { .. } | NotHeader { .. } => err::OBJECT_WRONG_TYPE,
        NameTooLong { .. } => err::INVALID_COMPONENT_NAME,
        UnknownDosType(_) | VariantMismatch { .. } | BadBlockSize(_) => err::NOT_A_DOS_DISK,
        _ => err::OBJECT_NOT_FOUND,
    }
}

/// Map `amiga_ffs::AllocError` onto §6's codes: `VolumeFull` -> 221 (disk
/// full, exactly what it means), `BitmapInvalid` -> 213 (this is the
/// backend's own version of "mounted a volume `validate()` flagged" --
/// an allocator refusing to hand out blocks from a bitmap mid-update is
/// precisely a not-validated volume). Everything else is an allocator
/// invariant this crate's own write ordering is supposed to make
/// unreachable (`NotCovered`, `DoubleFree`, `NotDurable`, `PageMissing`,
/// `BadBlockSize`) or a transport failure -- 205, same reasoning as
/// `map_read_error`'s catch-all.
fn map_alloc_error<E>(e: &AllocError<E>) -> u32 {
    use amiga_ffs::AllocError::*;
    match e {
        Read(re) => map_read_error(re),
        BitmapInvalid => err::NOT_VALIDATED,
        VolumeFull { .. } => err::DISK_FULL,
        _ => err::OBJECT_NOT_FOUND,
    }
}

/// Map `amiga_ffs::MutateError` onto §6's codes. The arms §6 requires:
/// `DuplicateName` -> 203 (exists), `DirectoryNotEmpty` -> 216,
/// `NotADirectory`/`NotAFile` -> 212 (wrong type), `NotFound` -> 205,
/// name/comment problems (`NameEmpty`, `NameTooLong`, `NameInvalidByte`,
/// `CommentTooLong`) -> 210 (invalid name). `LinkedTo` and
/// `IntoOwnSubtree` are both "this object cannot be touched in its
/// current relationship to something else" -> 202 (object in use), the
/// closest of §6's codes to that shape and not a guess this crate
/// invented: real AmigaDOS filesystems answer both of these same-shaped
/// refusals with `ERROR_OBJECT_IN_USE` too. `IsRoot` -> 212 (the volume
/// root is not a directory *entry*, which is exactly what "wrong type"
/// means here). `FileTooLarge` has no dedicated code in §6's table; 221
/// (disk full) is the closest available meaning -- both say "this
/// backend cannot hold what was asked for". `NotInChain`/
/// `NotInLinkChain` are volume corruption this crate's own writes never
/// produce -> 205, `map_read_error`'s catch-all reasoning.
fn map_mutate_error<E>(e: &MutateError<E>) -> u32 {
    use amiga_ffs::MutateError::*;
    match e {
        Read(re) => map_read_error(re),
        Alloc(ae) => map_alloc_error(ae),
        NameEmpty | NameTooLong { .. } | NameInvalidByte { .. } | CommentTooLong { .. } => {
            err::INVALID_COMPONENT_NAME
        }
        NotADirectory { .. } | NotAFile { .. } | IsRoot { .. } => err::OBJECT_WRONG_TYPE,
        NotFound { .. } => err::OBJECT_NOT_FOUND,
        DuplicateName { .. } => err::OBJECT_EXISTS,
        DirectoryNotEmpty { .. } => err::DIRECTORY_NOT_EMPTY,
        LinkedTo { .. } | IntoOwnSubtree { .. } => err::OBJECT_IN_USE,
        LinkTargetKind { .. } => err::OBJECT_WRONG_TYPE,
        SoftlinkPathTooLong { .. } => err::LINE_TOO_LONG,
        SoftlinkPathInvalidByte { .. } => err::INVALID_COMPONENT_NAME,
        FileTooLarge { .. } => err::DISK_FULL,
        _ => err::OBJECT_NOT_FOUND,
    }
}

/// Map `amiga_ffs::FormatError` onto §6's codes for `ACTION_FORMAT`.
/// None of these have a dedicated §6 code (§6's table is about ordinary
/// filesystem operations, and formatting is not one); the closest
/// available meanings: `NameEmpty`/`NameTooLong`/`NameInvalidByte` ->
/// 210 (invalid name), the same code the read/mutate paths use for
/// their own name problems. `BadBlockSize`/`BadReserved`/
/// `VolumeTooSmall`/`VolumeTooLarge`/`SinkTooSmall` are all "this
/// geometry cannot be formatted at all" -> 225 (not a DOS disk this
/// crate can produce), `map_read_error`'s own reasoning for geometry
/// this crate refuses to trust, applied to the write side. `Io` is a
/// transport failure -> 205, every other mapper's catch-all.
fn map_format_error<E>(e: &FormatError<E>) -> u32 {
    use FormatError::*;
    match e {
        NameEmpty | NameTooLong { .. } | NameInvalidByte { .. } => err::INVALID_COMPONENT_NAME,
        BadBlockSize(_)
        | BadReserved { .. }
        | ReservedTooSmall { .. }
        | VolumeTooSmall { .. }
        | VolumeTooLarge { .. }
        | SinkTooSmall { .. } => err::NOT_A_DOS_DISK,
        Io(_) => err::OBJECT_NOT_FOUND,
    }
}

// ---------------------------------------------------------------------------
// Guest memory helpers (§7)
// ---------------------------------------------------------------------------

/// A NUL-terminated string at the byte address `addr`, at most 16 KiB (more
/// than any soft link holds, so the filesystem's own length limit answers a
/// long path).
fn read_cstr(mem: &dyn GuestMemory, addr: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for i in 0..16384u32 {
        let b = *mem.read_bytes(addr.wrapping_add(i), 1)?.first()?;
        if b == 0 {
            return Some(out);
        }
        out.push(b);
    }
    None
}

/// Decode a BSTR (BCPL string: length byte, then that many Latin-1
/// bytes) reached through a BPTR (`addr = bptr << 2`). `None` if even
/// the length byte is unreadable.
///
/// If the declared length runs past what the containing span can supply
/// -- a hostile length byte, or a string that runs off the end of mapped
/// RAM -- this clips to what is actually there rather than failing the
/// whole read, per §7's "BSTR length bytes clipped to what the
/// containing guest RAM span can actually supply".
fn read_bstr(mem: &dyn GuestMemory, bptr: u32) -> Option<Vec<u8>> {
    let addr = bptr.wrapping_mul(4);
    let len = *mem.read_bytes(addr, 1)?.first()? as u32;
    if let Some(s) = mem.read_bytes(addr.wrapping_add(1), len) {
        return Some(s);
    }
    // The declared length runs past what is mapped: keep what is there.
    let mut out = Vec::with_capacity(len as usize);
    for i in 0..len {
        match mem.read_bytes(addr.wrapping_add(1).wrapping_add(i), 1) {
            Some(b) => out.push(b[0]),
            None => break,
        }
    }
    Some(out)
}

fn write_bstr_field(field: &mut [u8], bytes: &[u8]) {
    let cap = field.len().saturating_sub(1);
    let n = bytes.len().min(cap);
    field[0] = n as u8;
    field[1..1 + n].copy_from_slice(&bytes[..n]);
}

/// Fill a `FileInfoBlock` at its NDK `dos/dos.h` offsets: `fib_DiskKey`(0),
/// `fib_DirEntryType`(4), `fib_FileName` BCPL(8, 108 bytes),
/// `fib_Protection`(116), `fib_EntryType`(120), `fib_Size`(124),
/// `fib_NumBlocks`(128), `fib_Date`(132, 3 longs), `fib_Comment`
/// BCPL(144, 80 bytes), `fib_OwnerUID`(224)/`fib_OwnerGID`(226). Zeroes
/// the whole [`FIB_SIZE`]-byte structure first, so a reused guest buffer
/// never leaks a previous `EXAMINE`'s bytes into a field this call does
/// not set.
#[allow(clippy::too_many_arguments)]
fn fill_fib(
    fib: &mut [u8],
    disk_key: u32,
    dir_entry_type: i32,
    name: &[u8],
    protection: u32,
    size: u32,
    num_blocks: u32,
    date: DateStamp,
    comment: &[u8],
    owner: u32,
) {
    fib.iter_mut().for_each(|b| *b = 0);
    fib[0..4].copy_from_slice(&disk_key.to_be_bytes());
    fib[4..8].copy_from_slice(&(dir_entry_type as u32).to_be_bytes());
    write_bstr_field(&mut fib[8..116], name);
    fib[116..120].copy_from_slice(&protection.to_be_bytes());
    fib[120..124].copy_from_slice(&(dir_entry_type as u32).to_be_bytes());
    fib[124..128].copy_from_slice(&size.to_be_bytes());
    fib[128..132].copy_from_slice(&num_blocks.to_be_bytes());
    fib[132..136].copy_from_slice(&date.days.to_be_bytes());
    fib[136..140].copy_from_slice(&date.mins.to_be_bytes());
    fib[140..144].copy_from_slice(&date.ticks.to_be_bytes());
    write_bstr_field(&mut fib[144..224], comment);
    fib[224..226].copy_from_slice(&((owner >> 16) as u16).to_be_bytes());
    fib[226..228].copy_from_slice(&(owner as u16).to_be_bytes());
}

/// Fill an `InfoData` at its NDK `dos/dos.h` offsets: `id_NumSoftErrors`(0),
/// `id_UnitNumber`(4), `id_DiskState`(8), `id_NumBlocks`(12),
/// `id_NumBlocksUsed`(16), `id_BytesPerBlock`(20), `id_DiskType`(24),
/// `id_VolumeNode`(28), `id_InUse`(32). `id_UnitNumber` and
/// `id_VolumeNode` are left 0: this backend serves one volume with no
/// unit numbering of its own, and it has no address for the guest-side
/// `DeviceList` node `dos.library` owns; [`crate::dosdev`] sets
/// `id_VolumeNode` itself after this fills the rest.
fn fill_info_data(
    info: &mut [u8],
    num_blocks: u64,
    num_blocks_used: u64,
    bytes_per_block: u32,
    disk_type: u32,
    writable: bool,
) {
    info.iter_mut().for_each(|b| *b = 0);
    let disk_state = if writable {
        ID_VALIDATED
    } else {
        ID_WRITE_PROTECTED
    };
    info[8..12].copy_from_slice(&disk_state.to_be_bytes());
    // A partition of 2^32 blocks or more reports as many as the field holds.
    info[12..16].copy_from_slice(&u32::try_from(num_blocks).unwrap_or(u32::MAX).to_be_bytes());
    info[16..20].copy_from_slice(
        &u32::try_from(num_blocks_used)
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    info[20..24].copy_from_slice(&bytes_per_block.to_be_bytes());
    info[24..28].copy_from_slice(&disk_type.to_be_bytes());
    info[32..36].copy_from_slice(&DOSTRUE.to_be_bytes());
}

// ---------------------------------------------------------------------------
// PacketBackend
// ---------------------------------------------------------------------------

impl PacketBackend for FfsVolume {
    fn execute(&mut self, action: u32, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        self.execute_inner(action, args, mem)
    }
}

impl FfsVolume {
    fn execute_inner(
        &mut self,
        action: u32,
        args: [u32; 7],
        mem: &mut dyn GuestMemory,
    ) -> (u32, u32) {
        match action {
            // Legal at all times, inhibited or not -- the only four
            // exempt actions per §5's ACTION_INHIBIT/FORMAT section.
            action::INHIBIT => self.inhibit_action(args),
            action::FORMAT => self.format_action(args, mem),
            action::IS_FILESYSTEM => (DOSTRUE, 0),
            action::DISK_INFO => self.disk_info(args, mem),
            // Everything else refuses outright while inhibited: the
            // handles a lock/file action would resolve may name
            // structures from a `Volume`/`Mutator` that is about to be
            // (or already has been) discarded from under them.
            _ if self.inhibited => (DOSFALSE, err::NOT_A_DOS_DISK),
            action::LOCATE_OBJECT => self.locate_object(args, mem),
            action::FREE_LOCK => self.free_lock(args),
            action::COPY_DIR => self.copy_dir(args),
            action::PARENT => self.parent(args),
            action::SAME_LOCK => self.same_lock(args),
            action::EXAMINE_OBJECT => self.examine_object(args, mem),
            action::EXAMINE_NEXT => self.examine_next(args, mem),
            action::INFO => self.info(args, mem),
            action::FINDINPUT => self.find_input(args, mem),
            action::FINDOUTPUT => self.find_output(args, mem),
            action::FINDUPDATE => self.find_update(args, mem),
            action::END => self.end(args),
            action::READ => self.read_action(args, mem),
            action::WRITE => self.write_action(args, mem),
            action::SEEK => self.seek_action(args),
            action::SET_FILE_SIZE => self.set_file_size(args),
            action::CREATE_DIR => self.create_dir_action(args, mem),
            action::DELETE_OBJECT => self.delete_object(args, mem),
            action::RENAME_OBJECT => self.rename_object(args, mem),
            action::SET_PROTECT => self.set_protect(args, mem),
            action::SET_COMMENT => self.set_comment(args, mem),
            action::SET_DATE => self.set_date(args, mem),
            action::SET_OWNER => self.set_owner(args, mem),
            action::RENAME_DISK => self.rename_disk(args, mem),
            action::MAKE_LINK => self.make_link(args, mem),
            action::READ_LINK => self.read_link(args, mem),
            action::FLUSH => self.flush(),
            _ => (DOSFALSE, err::ACTION_NOT_KNOWN),
        }
    }
}

impl FfsVolume {
    /// Records the name the volume is reached by, so a soft link that names
    /// its own volume (`DH0:Tools`) is followed.
    pub(crate) fn set_mount_name(&mut self, name: &str) {
        self.mount_name = name.to_string();
    }

    fn locate_object(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let dir_lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[1]) {
            Some(n) => n,
            None => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        match self.walk(dir_lba, &name) {
            Ok(lba) => (self.dup_lock(lba), 0),
            Err(code) => (DOSFALSE, code),
        }
    }

    fn free_lock(&mut self, args: [u32; 7]) -> (u32, u32) {
        let lock = args[0];
        if lock == 0 {
            return (DOSTRUE, 0);
        }
        match self.handles.get(&lock) {
            Some(Handle::Lock(_)) => {
                self.handles.remove(&lock);
                self.dir_snapshots.remove(&lock);
                (DOSTRUE, 0)
            }
            _ => (DOSFALSE, err::OBJECT_NOT_FOUND),
        }
    }

    fn copy_dir(&mut self, args: [u32; 7]) -> (u32, u32) {
        match self.resolve_lock(args[0]) {
            Some(lba) => (self.dup_lock(lba), 0),
            None => (DOSFALSE, err::OBJECT_NOT_FOUND),
        }
    }

    fn parent(&mut self, args: [u32; 7]) -> (u32, u32) {
        let lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        if lba == self.volume().root_lba() {
            return (0, 0);
        }
        match self.parent_of(lba) {
            Ok(parent) => (self.dup_lock(parent), 0),
            Err(code) => (DOSFALSE, code),
        }
    }

    fn same_lock(&mut self, args: [u32; 7]) -> (u32, u32) {
        let a = self.resolve_lock(args[0]);
        let b = self.resolve_lock(args[1]);
        match (a, b) {
            (Some(x), Some(y)) if x == y => (DOSTRUE, 0),
            (Some(_), Some(_)) => (DOSFALSE, 0),
            _ => (DOSFALSE, err::OBJECT_NOT_FOUND),
        }
    }

    fn examine_object(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let root = self.volume().root_lba();
        let (dir_entry_type, name, protection, size, date, comment, owner, is_dir) = if lba == root
        {
            let (name, date) = {
                let vol = self.volume();
                let r = vol.root();
                (r.name.clone(), r.dir_altered)
            };
            (ST_ROOT, name, 0u32, 0u32, date, Vec::new(), 0u32, true)
        } else {
            let entry = match self.volume().entry_at(lba) {
                Ok(e) => e,
                Err(e) => return (DOSFALSE, map_read_error(&e)),
            };
            let comment = match self.volume().comment(&entry) {
                Ok(c) => c,
                Err(e) => return (DOSFALSE, map_read_error(&e)),
            };
            let is_dir = entry.kind.is_directory();
            (
                entry.kind.secondary_type(),
                entry.name,
                entry.protection,
                entry.byte_size,
                entry.date,
                comment,
                entry.owner,
                is_dir,
            )
        };
        // An examined directory is the one `EXAMINE_NEXT` steps through, as
        // it was now.
        if is_dir {
            match self.volume().read_dir(lba) {
                Ok(entries) => {
                    self.dir_snapshots.insert(args[0], entries);
                }
                Err(e) => return (DOSFALSE, map_read_error(&e)),
            }
        } else {
            self.dir_snapshots.remove(&args[0]);
        }
        let num_blocks = self.count_blocks(size, is_dir);
        let fib_addr = args[1].wrapping_mul(4);
        if !mem.is_mapped(fib_addr, FIB_SIZE) {
            return (DOSFALSE, err::BAD_NUMBER);
        }
        let mut fib = [0u8; FIB_SIZE as usize];
        fill_fib(
            &mut fib,
            0,
            dir_entry_type,
            &name,
            protection,
            size,
            num_blocks,
            date,
            &comment,
            owner,
        );
        mem.write_bytes(fib_addr, &fib);
        (DOSTRUE, 0)
    }

    fn examine_next(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let dir_lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let fib_addr = args[1].wrapping_mul(4);
        let key = match mem.read_bytes(fib_addr, 4) {
            Some(s) => u32::from_be_bytes(s.try_into().expect("read_bytes(_, 4) returns 4 bytes")),
            None => return (DOSFALSE, err::BAD_NUMBER),
        };
        // The snapshot `EXAMINE_OBJECT` took, or the directory as it is now
        // for a scan that began without one.
        if !self.dir_snapshots.contains_key(&args[0]) {
            match self.volume().read_dir(dir_lba) {
                Ok(entries) => {
                    self.dir_snapshots.insert(args[0], entries);
                }
                Err(e) => return (DOSFALSE, map_read_error(&e)),
            }
        }
        let index = key as usize;
        let Some(entry) = self.dir_snapshots[&args[0]].get(index).cloned() else {
            return (DOSFALSE, err::NO_MORE_ENTRIES);
        };
        let entry = &entry;
        let is_dir = entry.kind.is_directory();
        let comment = match self.volume().comment(entry) {
            Ok(c) => c,
            Err(e) => return (DOSFALSE, map_read_error(&e)),
        };
        // A hard link is listed under its own name and type, but with its
        // target's protection, date and owner, which real FFS keeps in step
        // (see `resolve_meta_target`). One that leads nowhere shows its own.
        let shown = match entry.kind {
            EntryKind::LinkFile | EntryKind::LinkDir => self.volume().resolve_link(entry).ok(),
            _ => None,
        };
        let shown = shown.as_ref().unwrap_or(entry);
        let (dir_entry_type, name, protection, size, date, owner) = (
            entry.kind.secondary_type(),
            entry.name.clone(),
            shown.protection,
            entry.byte_size,
            shown.date,
            shown.owner,
        );
        let num_blocks = self.count_blocks(size, is_dir);
        if !mem.is_mapped(fib_addr, FIB_SIZE) {
            return (DOSFALSE, err::BAD_NUMBER);
        }
        let mut fib = [0u8; FIB_SIZE as usize];
        fill_fib(
            &mut fib,
            (index + 1) as u32,
            dir_entry_type,
            &name,
            protection,
            size,
            num_blocks,
            date,
            &comment,
            owner,
        );
        mem.write_bytes(fib_addr, &fib);
        (DOSTRUE, 0)
    }

    fn fill_disk_info(&mut self, info_bptr: u32, mem: &mut dyn GuestMemory) -> (u32, u32) {
        let block_count = self.volume().block_count();
        let block_size = self.volume().block_size() as u32;
        let dos_type = self.volume().variant().dostype();
        let used = self.blocks_used();
        let writable = self.writable;
        let info_addr = info_bptr.wrapping_mul(4);
        if !mem.is_mapped(info_addr, INFO_DATA_SIZE) {
            return (DOSFALSE, err::BAD_NUMBER);
        }
        let mut info = [0u8; INFO_DATA_SIZE as usize];
        fill_info_data(&mut info, block_count, used, block_size, dos_type, writable);
        mem.write_bytes(info_addr, &info);
        (DOSTRUE, 0)
    }

    fn info(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        // The lock arg selects which of a handler's several volumes to
        // describe; this backend serves exactly one (`VOL_COUNT` = 1),
        // so it is not consulted -- `DISK_INFO` already answers the same
        // question for the one volume there is.
        self.fill_disk_info(args[1], mem)
    }

    fn disk_info(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        self.fill_disk_info(args[0], mem)
    }

    fn open_for_find(
        &mut self,
        args: [u32; 7],
        mem: &mut dyn GuestMemory,
    ) -> Result<(u64, Vec<u8>), (u32, u32)> {
        let dir_lba = self
            .resolve_lock(args[1])
            .ok_or((DOSFALSE, err::OBJECT_NOT_FOUND))?;
        let name = match read_bstr(mem, args[2]) {
            Some(n) if !n.is_empty() => n,
            _ => return Err((DOSFALSE, err::INVALID_COMPONENT_NAME)),
        };
        self.split_parent(dir_lba, &name)
            .map_err(|code| (DOSFALSE, code))
    }

    /// Registers an open file on the header block `header_lba` and answers
    /// the `FIND*` packet that asked for it.
    fn open_file(&mut self, parent_lba: u64, name: Vec<u8>, header_lba: u64) -> (u32, u32) {
        let h = self.alloc_handle(Handle::File(OpenFile {
            parent_lba,
            name,
            header_lba,
            position: 0,
            chain: None,
        }));
        (DOSTRUE, h)
    }

    /// Creates the empty file `leaf` in `parent_lba` and opens it; a
    /// read-only volume refuses with `ERROR_DISK_WRITE_PROTECTED`.
    fn create_and_open(&mut self, parent_lba: u64, leaf: Vec<u8>) -> (u32, u32) {
        let Some(mutator) = self.mutator_mut() else {
            return (DOSFALSE, err::WRITE_PROTECTED);
        };
        match mutator.create_file(parent_lba, &leaf, &Metadata::new(), &[]) {
            Ok(lba) => self.open_file(parent_lba, leaf, lba),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    /// `ACTION_FINDINPUT`. MODE_OLDFILE is *not* read-only: AmigaDOS
    /// permits writing through a FINDINPUT handle (DiskSpeed 4.2's own
    /// Write test does exactly this -- Open(..., MODE_OLDFILE), Seek(0),
    /// Write). A read-only volume still refuses the `Write` itself.
    fn find_input(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let (parent_lba, leaf) = match self.open_for_find(args, mem) {
            Ok(p) => p,
            Err(res) => return res,
        };
        match self.lookup_followed(parent_lba, leaf) {
            Ok((parent_lba, leaf, Some(entry))) if entry.kind == EntryKind::File => {
                self.open_file(parent_lba, leaf, entry.lba)
            }
            Ok((_, _, Some(_))) => (DOSFALSE, err::OBJECT_WRONG_TYPE),
            Ok((_, _, None)) => (DOSFALSE, err::OBJECT_NOT_FOUND),
            Err(code) => (DOSFALSE, code),
        }
    }

    fn find_output(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let (parent_lba, leaf) = match self.open_for_find(args, mem) {
            Ok(p) => p,
            Err(res) => return res,
        };
        let (parent_lba, leaf, existing) = match self.lookup_followed(parent_lba, leaf) {
            Ok(found) => found,
            Err(code) => return (DOSFALSE, code),
        };
        match existing {
            Some(entry) if entry.kind != EntryKind::File => (DOSFALSE, err::OBJECT_WRONG_TYPE),
            Some(entry) if entry.protection & amiga_ffs::meta::FIBF_WRITE != 0 => {
                (DOSFALSE, err::WRITE_PROTECTED_FILE)
            }
            // Truncating a file someone has open would leave their position
            // beyond its end.
            Some(entry) if self.in_use(entry.lba) => (DOSFALSE, err::OBJECT_IN_USE),
            Some(entry) => {
                let mutator = self.mutator_mut().expect("writable checked above");
                match mutator.truncate(parent_lba, &leaf, 0) {
                    Ok(()) => self.open_file(parent_lba, leaf, entry.lba),
                    Err(e) => (DOSFALSE, map_mutate_error(&e)),
                }
            }
            None => self.create_and_open(parent_lba, leaf),
        }
    }

    /// `ACTION_FINDUPDATE` (`MODE_READWRITE`): opens the file, creating it
    /// if it is not there.
    ///
    /// On a read-only volume this is what Kickstart 3.1's FFS does on a
    /// write-protected floppy (checked under Copperline for the host-volume
    /// path, see `dosfile::open_host_file_for_mode`): a file that exists
    /// opens, and a later `Write` fails with `ERROR_DISK_WRITE_PROTECTED`;
    /// one that does not is refused with that error, since it would have
    /// to be created.
    fn find_update(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let (parent_lba, leaf) = match self.open_for_find(args, mem) {
            Ok(p) => p,
            Err(res) => return res,
        };
        let (parent_lba, leaf, existing) = match self.lookup_followed(parent_lba, leaf) {
            Ok(found) => found,
            Err(code) => return (DOSFALSE, code),
        };
        match existing {
            Some(entry) if entry.kind != EntryKind::File => (DOSFALSE, err::OBJECT_WRONG_TYPE),
            Some(entry) if !self.writable => self.open_file(parent_lba, leaf, entry.lba),
            Some(entry) if entry.protection & amiga_ffs::meta::FIBF_WRITE != 0 => {
                (DOSFALSE, err::WRITE_PROTECTED_FILE)
            }
            Some(entry) => self.open_file(parent_lba, leaf, entry.lba),
            None => self.create_and_open(parent_lba, leaf),
        }
    }

    fn end(&mut self, args: [u32; 7]) -> (u32, u32) {
        match self.handles.get(&args[0]) {
            Some(Handle::File(_)) => {
                self.handles.remove(&args[0]);
                (DOSTRUE, 0)
            }
            _ => (DOSFALSE, err::OBJECT_NOT_FOUND),
        }
    }

    /// Takes the block chain of the file open as `handle` out of the
    /// handle's cache, walking the file's header and extension blocks if it
    /// is not there. The caller gives it back with [`Self::keep_chain`]
    /// when it has not changed the file. `Err` is the `RES2` code.
    fn take_chain(&mut self, handle: u32) -> Result<FileChain, u32> {
        let Some(Handle::File(f)) = self.handles.get_mut(&handle) else {
            return Err(err::OBJECT_NOT_FOUND);
        };
        if let Some(chain) = f.chain.take() {
            return Ok(chain);
        }
        let header_lba = f.header_lba;
        self.volume()
            .file_chain(header_lba)
            .map_err(|e| map_read_error(&e))
    }

    fn keep_chain(&mut self, handle: u32, chain: FileChain) {
        if let Some(Handle::File(f)) = self.handles.get_mut(&handle) {
            f.chain = Some(chain);
        }
    }

    /// Drops the cached chain of every handle open on the file at
    /// `header_lba`: it is about to change length.
    fn forget_chains(&mut self, header_lba: u64) {
        for h in self.handles.values_mut() {
            if let Handle::File(f) = h
                && f.header_lba == header_lba
            {
                f.chain = None;
            }
        }
    }

    fn read_action(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let pos = match self.handles.get(&args[0]) {
            Some(Handle::File(f)) => f.position,
            // Not `DOSFALSE`, which as a count is a clean end of file.
            _ => return (READ_WRITE_ERROR, err::OBJECT_NOT_FOUND),
        };
        if !mem.is_mapped(args[1], args[2]) {
            return (READ_WRITE_ERROR, err::BAD_NUMBER);
        }
        let chain = match self.take_chain(args[0]) {
            Ok(c) => c,
            Err(code) => return (READ_WRITE_ERROR, code),
        };
        let mut out = vec![0u8; args[2] as usize];
        let n = match self.volume().read_range(&chain, pos, &mut out) {
            Ok(n) => n,
            Err(e) => return (READ_WRITE_ERROR, map_read_error(&e)),
        };
        self.keep_chain(args[0], chain);
        mem.write_bytes(args[1], &out[..n]);
        if let Some(Handle::File(f)) = self.handles.get_mut(&args[0]) {
            f.position += n as u64;
        }
        (n as u32, 0)
    }

    fn write_action(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        let (parent_lba, name, header_lba, pos) = match self.handles.get(&args[0]) {
            Some(Handle::File(f)) => (f.parent_lba, f.name.clone(), f.header_lba, f.position),
            // Not `DOSFALSE`, which as a count is "nothing written".
            _ => return (READ_WRITE_ERROR, err::OBJECT_NOT_FOUND),
        };
        if !self.writable {
            return (READ_WRITE_ERROR, err::WRITE_PROTECTED);
        }
        let data = match mem.read_bytes(args[1], args[2]) {
            Some(b) => b,
            None => return (READ_WRITE_ERROR, err::BAD_NUMBER),
        };
        self.forget_chains(header_lba);
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.write_file(parent_lba, &name, pos, &data) {
            Ok(_) => {
                let written = data.len() as u64;
                if let Some(Handle::File(f)) = self.handles.get_mut(&args[0]) {
                    f.position += written;
                }
                (written as u32, 0)
            }
            Err(e) => (READ_WRITE_ERROR, map_mutate_error(&e)),
        }
    }

    fn seek_action(&mut self, args: [u32; 7]) -> (u32, u32) {
        let old_pos = match self.handles.get(&args[0]) {
            Some(Handle::File(f)) => f.position,
            _ => return (READ_WRITE_ERROR, err::OBJECT_NOT_FOUND),
        };
        let size = match self.take_chain(args[0]) {
            Ok(chain) => {
                let size = chain.byte_size as i64;
                self.keep_chain(args[0], chain);
                size
            }
            Err(code) => return (READ_WRITE_ERROR, code),
        };
        let offset = args[1] as i32 as i64;
        let mode = args[2] as i32;
        let base: i64 = match mode {
            -1 => 0,             // OFFSET_BEGINNING
            0 => old_pos as i64, // OFFSET_CURRENT
            1 => size,           // OFFSET_END
            _ => return (READ_WRITE_ERROR, err::BAD_NUMBER),
        };
        let new_pos = base + offset;
        // A position outside the file is an error, as in dos.library's Seek.
        if !(0..=size).contains(&new_pos) {
            return (READ_WRITE_ERROR, err::SEEK_ERROR);
        }
        let new_pos = new_pos as u64;
        if let Some(Handle::File(f)) = self.handles.get_mut(&args[0]) {
            f.position = new_pos;
        }
        (old_pos as u32, 0)
    }

    fn set_file_size(&mut self, args: [u32; 7]) -> (u32, u32) {
        let (parent_lba, name, header_lba, pos) = match self.handles.get(&args[0]) {
            Some(Handle::File(f)) => (f.parent_lba, f.name.clone(), f.header_lba, f.position),
            _ => return (READ_WRITE_ERROR, err::OBJECT_NOT_FOUND),
        };
        if !self.writable {
            return (READ_WRITE_ERROR, err::WRITE_PROTECTED);
        }
        let size = match self.take_chain(args[0]) {
            Ok(chain) => chain.byte_size as i64,
            Err(code) => return (READ_WRITE_ERROR, code),
        };
        let offset = args[1] as i32 as i64;
        let mode = args[2] as i32;
        let base: i64 = match mode {
            -1 => 0,
            0 => pos as i64,
            1 => size,
            _ => return (READ_WRITE_ERROR, err::BAD_NUMBER),
        };
        let new_size = (base + offset).max(0) as u64;
        self.forget_chains(header_lba);
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.truncate(parent_lba, &name, new_size) {
            Ok(()) => {
                // The cursor does not stay beyond the new end.
                if let Some(Handle::File(f)) = self.handles.get_mut(&args[0]) {
                    f.position = f.position.min(new_size);
                }
                (new_size as u32, 0)
            }
            Err(e) => (READ_WRITE_ERROR, map_mutate_error(&e)),
        }
    }

    fn create_dir_action(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (0, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (0, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[1]) {
            Some(n) if !n.is_empty() => n,
            _ => return (0, err::INVALID_COMPONENT_NAME),
        };
        let (parent_lba, leaf) = match self.split_parent(dir_lba, &name) {
            Ok(p) => p,
            Err(code) => return (0, code),
        };
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.create_dir(parent_lba, &leaf, &Metadata::new()) {
            Ok(lba) => (self.alloc_handle(Handle::Lock(lba)), 0),
            Err(e) => (0, map_mutate_error(&e)),
        }
    }

    /// `ACTION_MAKE_LINK`. A hard link needs the target on this volume (a
    /// lock of its own); a soft link stores the path as given.
    fn make_link(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[1]) {
            Some(n) if !n.is_empty() => n,
            _ => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let (parent_lba, leaf) = match self.split_parent(dir_lba, &name) {
            Ok(p) => p,
            Err(code) => return (DOSFALSE, code),
        };
        let result = if args[3] == 0 {
            let Some(target) = self.resolve_lock(args[2]) else {
                return (DOSFALSE, err::OBJECT_NOT_FOUND);
            };
            let mutator = self.mutator_mut().expect("writable checked above");
            mutator.create_hardlink(parent_lba, &leaf, &Metadata::new(), target)
        } else {
            let Some(path) = read_cstr(mem, args[2]) else {
                return (DOSFALSE, err::BAD_NUMBER);
            };
            let mutator = self.mutator_mut().expect("writable checked above");
            mutator.create_softlink(parent_lba, &leaf, &Metadata::new(), &path)
        };
        match result {
            Ok(_) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    /// `ACTION_READ_LINK`: the path a soft link stores, as it is, into the
    /// guest's buffer (NUL-terminated).
    fn read_link(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        const FAILED: u32 = 0xFFFF_FFFF;
        const TOO_SMALL: u32 = 0xFFFF_FFFE;
        let dir_lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (FAILED, err::OBJECT_NOT_FOUND),
        };
        let Some(path) = read_cstr(mem, args[1]) else {
            return (FAILED, err::BAD_NUMBER);
        };
        let (parent, leaf) = match self.split_parent(dir_lba, &path) {
            Ok(p) => p,
            Err(code) => return (FAILED, code),
        };
        let entry = match self.volume().lookup(parent, &leaf) {
            Ok(Some(e)) => e,
            Ok(None) => return (FAILED, err::OBJECT_NOT_FOUND),
            Err(e) => return (FAILED, map_read_error(&e)),
        };
        if entry.kind != EntryKind::SoftLink {
            return (FAILED, err::OBJECT_WRONG_TYPE);
        }
        let target = match self.volume().read_softlink(entry.lba) {
            Ok(t) => t,
            Err(e) => return (FAILED, map_read_error(&e)),
        };
        let size = args[3] as usize;
        if target.len() + 1 > size {
            return (TOO_SMALL, err::LINE_TOO_LONG);
        }
        let mut out = target.clone();
        out.push(0);
        if !mem.write_bytes(args[2], &out) {
            return (FAILED, err::BAD_NUMBER);
        }
        (target.len() as u32, 0)
    }

    fn delete_object(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[1]) {
            Some(n) if !n.is_empty() => n,
            _ => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let (parent_lba, leaf) = match self.split_parent(dir_lba, &name) {
            Ok(p) => p,
            Err(code) => return (DOSFALSE, code),
        };
        match self.volume().lookup(parent_lba, &leaf) {
            Ok(Some(entry)) => {
                if self.in_use(entry.lba) {
                    return (DOSFALSE, err::OBJECT_IN_USE);
                }
                if entry.protection & amiga_ffs::meta::FIBF_DELETE != 0 {
                    return (DOSFALSE, err::DELETE_PROTECTED);
                }
            }
            Ok(None) => return (DOSFALSE, err::OBJECT_NOT_FOUND),
            Err(e) => return (DOSFALSE, map_read_error(&e)),
        }
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.delete(parent_lba, &leaf) {
            Ok(_) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    fn rename_object(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let src_dir = match self.resolve_lock(args[0]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let src_name = match read_bstr(mem, args[1]) {
            Some(n) if !n.is_empty() => n,
            _ => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let dst_dir = match self.resolve_lock(args[2]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let dst_name = match read_bstr(mem, args[3]) {
            Some(n) if !n.is_empty() => n,
            _ => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let (src_parent, src_leaf) = match self.split_parent(src_dir, &src_name) {
            Ok(p) => p,
            Err(code) => return (DOSFALSE, code),
        };
        let (dst_parent, dst_leaf) = match self.split_parent(dst_dir, &dst_name) {
            Ok(p) => p,
            Err(code) => return (DOSFALSE, code),
        };
        match self.volume().lookup(src_parent, &src_leaf) {
            Ok(Some(entry)) if self.in_use(entry.lba) => {
                return (DOSFALSE, err::OBJECT_IN_USE);
            }
            Ok(_) => {}
            Err(e) => return (DOSFALSE, map_read_error(&e)),
        }
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.rename(src_parent, &src_leaf, dst_parent, &dst_leaf) {
            Ok(()) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    /// Resolve the target of `SET_PROTECT`/`SET_COMMENT`/`SET_DATE`/
    /// `SET_OWNER`: an empty name means "the lock itself" (real AmigaDOS's
    /// convention for these actions), anything else is a path relative to it.
    ///
    /// `follow` is for all but `SET_COMMENT`: a link then stands for what it
    /// names. On Kickstart 3.1 `SetOwner` and `SetProtection` through a hard
    /// or a soft link change the target (measured under Copperline), and the
    /// AmigaDOS Manual says the same of `SET_DATE`, but that a comment is
    /// the link's own.
    fn resolve_meta_target(&mut self, dir_lba: u64, name: &[u8], follow: bool) -> Result<u64, u32> {
        if name.is_empty() {
            return Ok(dir_lba);
        }
        let (parent, leaf) = self.split_parent(dir_lba, name)?;
        let entry = if follow {
            self.lookup_followed(parent, leaf)?.2
        } else {
            self.volume()
                .lookup(parent, &leaf)
                .map_err(|e| map_read_error(&e))?
        };
        entry.map(|e| e.lba).ok_or(err::OBJECT_NOT_FOUND)
    }

    fn set_protect(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[1]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[2]) {
            Some(n) => n,
            None => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let target = match self.resolve_meta_target(dir_lba, &name, true) {
            Ok(t) => t,
            Err(code) => return (DOSFALSE, code),
        };
        let mask = args[3];
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.set_metadata(target, &MetaUpdate::new().protection(mask)) {
            Ok(()) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    fn set_owner(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[1]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[2]) {
            Some(n) => n,
            None => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let target = match self.resolve_meta_target(dir_lba, &name, true) {
            Ok(t) => t,
            Err(code) => return (DOSFALSE, code),
        };
        let owner = args[3];
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.set_metadata(target, &MetaUpdate::new().owner(owner)) {
            Ok(()) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    fn set_comment(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[1]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[2]) {
            Some(n) => n,
            None => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let target = match self.resolve_meta_target(dir_lba, &name, false) {
            Ok(t) => t,
            Err(code) => return (DOSFALSE, code),
        };
        let comment = match read_bstr(mem, args[3]) {
            Some(c) => c,
            None => return (DOSFALSE, err::BAD_NUMBER),
        };
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.set_metadata(target, &MetaUpdate::new().comment(&comment)) {
            Ok(()) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    /// `ACTION_RENAME_DISK`: the volume gets a new name, written to its root
    /// block. Needs a writable volume; refused while inhibited like any
    /// ordinary action.
    fn rename_disk(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let name = match read_bstr(mem, args[0]) {
            Some(n) if valid_volume_name(&n) => n,
            _ => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.relabel(&name) {
            Ok(()) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    fn set_date(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let dir_lba = match self.resolve_lock(args[1]) {
            Some(l) => l,
            None => return (DOSFALSE, err::OBJECT_NOT_FOUND),
        };
        let name = match read_bstr(mem, args[2]) {
            Some(n) => n,
            None => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let target = match self.resolve_meta_target(dir_lba, &name, true) {
            Ok(t) => t,
            Err(code) => return (DOSFALSE, code),
        };
        // `DateStamp APTR`: a real address, not a BPTR (§5's own wording),
        // pointing at three big-endian longs: days, mins, ticks.
        let stamp = match mem.read_bytes(args[3], 12) {
            Some(b) => DateStamp {
                days: u32::from_be_bytes(b[0..4].try_into().expect("4 bytes")),
                mins: u32::from_be_bytes(b[4..8].try_into().expect("4 bytes")),
                ticks: u32::from_be_bytes(b[8..12].try_into().expect("4 bytes")),
            },
            None => return (DOSFALSE, err::BAD_NUMBER),
        };
        let mutator = self.mutator_mut().expect("writable checked above");
        match mutator.set_metadata(target, &MetaUpdate::new().date(stamp)) {
            Ok(()) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_mutate_error(&e)),
        }
    }

    /// `ACTION_FLUSH`: best-effort `sync_data` on the underlying file.
    /// Every write already lands on the medium immediately (`amiga-ffs`
    /// writes through, nothing here buffers), so this has no bookkeeping
    /// of its own to do; a failed `sync_data` (e.g. a device that does
    /// not support it) is not reported as a filesystem error, since the
    /// bytes it would have flushed are already correct on the medium as
    /// far as this backend's own model of it goes.
    fn flush(&mut self) -> (u32, u32) {
        if let Backing::Writable(m) = &mut self.backing {
            let _ = m.volume().source_mut().dev.borrow_mut().sync();
        }
        (DOSTRUE, 0)
    }

    /// `ACTION_INHIBIT`, Arg1 nonzero = inhibit, zero = un-inhibit --
    /// AmigaDOS's own convention is a plain `BOOL`, not the `DOSTRUE`/
    /// `DOSFALSE` result convention, so any nonzero value counts.
    ///
    /// Inhibiting: flushes to durable storage, drops every open handle
    /// (they name structures about to be invalidated by the `FORMAT`
    /// this is almost always in service of), and enters the inhibited
    /// state. Allowed on a read-only volume too (`Inhibit` stops activity
    /// and does not need to write; a tool may inhibit a write-protected disk
    /// to swap or verify it): it is the `FORMAT` after it that is refused
    /// there, with `ERROR_WRITE_PROTECTED` (214).
    /// Idempotent: inhibiting an already-inhibited volume just succeeds.
    ///
    /// Un-inhibiting: remounts (see [`Self::remount`]) and leaves the
    /// inhibited state on success. Idempotent the same way: un-inhibiting
    /// a volume that was never inhibited succeeds without remounting.
    fn inhibit_action(&mut self, args: [u32; 7]) -> (u32, u32) {
        let want_inhibit = args[0] != 0;
        if want_inhibit {
            if self.inhibited {
                return (DOSTRUE, 0);
            }
            let _ = self.flush();
            self.handles.clear();
            self.dir_snapshots.clear();
            self.inhibited = true;
            (DOSTRUE, 0)
        } else {
            if !self.inhibited {
                return (DOSTRUE, 0);
            }
            match self.remount() {
                Ok(()) => {
                    self.inhibited = false;
                    (DOSTRUE, 0)
                }
                Err(code) => (DOSFALSE, code),
            }
        }
    }

    /// `ACTION_FORMAT`, Arg1 = volume-name BSTR, Arg2 = dostype. Legal
    /// only while `ACTION_INHIBIT(TRUE)`'d -- otherwise
    /// `ERROR_OBJECT_IN_USE` (202), matching real AmigaDOS handlers that
    /// refuse a low-level format on a mounted, un-inhibited volume.
    ///
    /// Only QUICK format is meaningful here: there is no block device
    /// under this handler for a full low-level pass to write to --
    /// `amiga-ffs::format` *is* the QUICK-format operation, laying down
    /// a fresh empty filesystem without touching anything below the
    /// filesystem layer, which is exactly right since there is nothing
    /// below it to touch.
    ///
    /// Reformats in place through the medium the current (still open)
    /// `Mutator` already holds -- no remount here; that is
    /// `ACTION_INHIBIT(FALSE)`'s job, matching real `C:Format`'s
    /// INHIBIT(TRUE) -> FORMAT -> INHIBIT(FALSE) sequence.
    fn format_action(&mut self, args: [u32; 7], mem: &mut dyn GuestMemory) -> (u32, u32) {
        if !self.inhibited {
            return (DOSFALSE, err::OBJECT_IN_USE);
        }
        if !self.writable {
            return (DOSFALSE, err::WRITE_PROTECTED);
        }
        let name = match read_bstr(mem, args[0]) {
            Some(n) if valid_volume_name(&n) => n,
            _ => return (DOSFALSE, err::INVALID_COMPONENT_NAME),
        };
        let dostype = args[1];
        let variant = match Variant::from_dostype(dostype) {
            Some(v) => v,
            // A dostype this crate cannot format (not a DOS\0-DOS\7
            // member `amiga-ffs::Variant` recognises) -> "not a DOS
            // disk", the same code the read side uses for a dostype it
            // cannot mount.
            None => return (DOSFALSE, err::NOT_A_DOS_DISK),
        };
        let opts = FormatOptions::new(variant, self.len_blocks, &name).reserved(self.reserved);
        let mutator = match self.mutator_mut() {
            Some(m) => m,
            // Unreachable in practice: `self.writable` was just checked
            // and `Backing::Writable` is exactly what `self.writable`
            // means. Kept as a real refusal rather than an `expect`,
            // since panicking a filesystem backend on any input shape is
            // exactly what §7's hostility rules forbid.
            None => return (DOSFALSE, err::WRITE_PROTECTED),
        };
        let mut vol = mutator.volume();
        let medium = vol.source_mut();
        match ffs_format(medium, &opts) {
            Ok(_) => (DOSTRUE, 0),
            Err(e) => (DOSFALSE, map_format_error(&e)),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::diskimage::MemBlockDevice;
    use amiga_ffs::{FormatOptions, populate::Populator};
    use std::cell::RefCell;
    use std::rc::Rc;

    // -- a minimal fake GuestMemory over a Vec<u8>, to drive the backend
    // without a whole runtime. ------

    struct FakeMem(Vec<u8>);

    impl GuestMemory for FakeMem {
        fn is_mapped(&self, addr: u32, len: u32) -> bool {
            addr.checked_add(len)
                .is_some_and(|end| end as usize <= self.0.len())
        }
        fn read_bytes(&self, addr: u32, len: u32) -> Option<Vec<u8>> {
            GuestMemory::is_mapped(self, addr, len)
                .then(|| self.0[addr as usize..(addr + len) as usize].to_vec())
        }
        fn write_bytes(&mut self, addr: u32, data: &[u8]) -> bool {
            let ok = GuestMemory::is_mapped(self, addr, data.len() as u32);
            if ok {
                self.0[addr as usize..addr as usize + data.len()].copy_from_slice(data);
            }
            ok
        }
    }

    const RAM_SIZE: usize = 64 * 1024;
    fn ram() -> FakeMem {
        FakeMem(vec![0u8; RAM_SIZE])
    }

    /// Write a BSTR at `addr` in `ram`, returning the BPTR to pass on the
    /// wire (`addr / 4`; every address used here is 4-aligned).
    fn put_bstr(ram: &mut FakeMem, addr: u32, s: &[u8]) -> u32 {
        assert!(addr.is_multiple_of(4));
        ram.0[addr as usize] = s.len() as u8;
        ram.0[addr as usize + 1..addr as usize + 1 + s.len()].copy_from_slice(s);
        addr / 4
    }

    // -- an in-memory BlockSource/BlockSink for building test volumes,
    // independent of the production Medium (test-only). ------------

    struct MemMedium {
        data: Vec<u8>,
        block_size: usize,
    }

    impl MemMedium {
        fn new(blocks: u64, block_size: usize) -> Self {
            Self {
                data: vec![0u8; blocks as usize * block_size],
                block_size,
            }
        }
    }

    impl amiga_ffs::BlockSource for MemMedium {
        type Error = std::convert::Infallible;
        fn block_size(&self) -> usize {
            self.block_size
        }
        fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
            let off = lba as usize * self.block_size;
            buf.copy_from_slice(&self.data[off..off + self.block_size]);
            Ok(())
        }
        fn block_count(&self) -> Option<u64> {
            Some(self.data.len() as u64 / self.block_size as u64)
        }
    }

    impl amiga_ffs::BlockSink for MemMedium {
        type Error = std::convert::Infallible;
        fn block_size(&self) -> usize {
            self.block_size
        }
        fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), Self::Error> {
            let off = lba as usize * self.block_size;
            self.data[off..off + self.block_size].copy_from_slice(buf);
            Ok(())
        }
        fn block_count(&self) -> Option<u64> {
            Some(self.data.len() as u64 / self.block_size as u64)
        }
    }

    const BLOCK_SIZE: usize = 512;
    const BLOCKS: u64 = 2000;
    const BIG_FILE_LEN: usize = BLOCK_SIZE * 3 + 17;

    /// Build a bare (RDB-less) FFS volume with a known layout, write it
    /// and return its bytes.
    ///
    /// Contents: `readme.txt` (known text), a `sub` directory holding
    /// `nested.txt`, a Latin-1-named file, `secret.txt` with protection
    /// bits and a comment set, and `big.dat` spanning multiple 512-byte
    /// FFS data blocks (no per-block header, so "multiple blocks" is
    /// exactly "more than 512 bytes").
    pub(crate) fn build_test_volume() -> Vec<u8> {
        let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"TestVol");
        let medium = MemMedium::new(BLOCKS, BLOCK_SIZE);
        let mut pop = Populator::new(medium, &opts).unwrap();
        let root = pop.root_lba();

        pop.create_file(root, b"readme.txt", &Metadata::new(), b"hello, pktvol")
            .unwrap();

        let sub = pop.create_dir(root, b"sub", &Metadata::new()).unwrap();
        pop.create_file(sub, b"nested.txt", &Metadata::new(), b"nested content")
            .unwrap();

        // Latin-1 name: 'e' with an acute accent (0xE9) is not ASCII and
        // not valid UTF-8 on its own -- exactly the case a reader that
        // assumes UTF-8 mishandles.
        let latin1_name: &[u8] = &[0xE9, b'd', b'i', b't', b'.', b't', b'x', b't'];
        pop.create_file(root, latin1_name, &Metadata::new(), b"accented name")
            .unwrap();

        pop.create_file(
            root,
            b"secret.txt",
            &Metadata::new()
                .protection(amiga_ffs::meta::FIBF_ARCHIVE)
                .comment(b"a test comment"),
            b"secret data",
        )
        .unwrap();

        let big = vec![0x5Au8; BIG_FILE_LEN];
        pop.create_file(root, b"big.dat", &Metadata::new(), &big)
            .unwrap();

        pop.finish().unwrap().data
    }

    fn open_with(writable: bool) -> FfsVolume {
        let disk = MemBlockDevice::from_bytes(build_test_volume(), false);
        FfsVolume::open(Rc::new(RefCell::new(disk)), writable, None).unwrap()
    }

    fn open_ro() -> FfsVolume {
        open_with(false)
    }

    fn open_rw() -> FfsVolume {
        open_with(true)
    }

    fn args1(a1: u32) -> [u32; 7] {
        [a1, 0, 0, 0, 0, 0, 0]
    }
    fn args2(a1: u32, a2: u32) -> [u32; 7] {
        [a1, a2, 0, 0, 0, 0, 0]
    }
    fn args3(a1: u32, a2: u32, a3: u32) -> [u32; 7] {
        [a1, a2, a3, 0, 0, 0, 0]
    }
    fn args4(a1: u32, a2: u32, a3: u32, a4: u32) -> [u32; 7] {
        [a1, a2, a3, a4, 0, 0, 0]
    }

    #[test]
    fn locate_and_examine_root() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (res1, res2) = vol.execute(action::EXAMINE_OBJECT, args2(0, 0x1000 / 4), &mut mem);
        assert_eq!((res1, res2), (DOSTRUE, 0));
        let fib_addr = 0x1000;
        assert_eq!(mem.0[fib_addr + 4..fib_addr + 8], ST_ROOT.to_be_bytes());
    }

    #[test]
    fn locate_object_by_path() {
        let mut vol = open_ro();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"sub/nested.txt");
        let (res1, res2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!(res2, 0);
        assert_ne!(res1, 0);

        // EXAMINE the resulting lock and check the FIB fields land at the
        // documented offsets, big-endian, BCPL name.
        let fib_bptr = 0x3000 / 4;
        let (r1, r2) = vol.execute(action::EXAMINE_OBJECT, args2(res1, fib_bptr), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
        let fib = 0x3000;
        assert_eq!(mem.0[fib + 8], b"nested.txt".len() as u8);
        assert_eq!(&mem.0[fib + 9..fib + 9 + 10], b"nested.txt");
        assert_eq!(
            u32::from_be_bytes(mem.0[fib + 124..fib + 128].try_into().unwrap()),
            b"nested content".len() as u32
        );
    }

    #[test]
    fn locate_object_not_found() {
        let mut vol = open_ro();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"does-not-exist");
        let (res1, res2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!((res1, res2), (DOSFALSE, err::OBJECT_NOT_FOUND));
    }

    #[test]
    fn examine_next_full_directory_enumeration() {
        let mut vol = open_ro();
        let mut mem = ram();
        let fib_bptr = 0x4000 / 4;
        let mut names: Vec<Vec<u8>> = Vec::new();
        loop {
            let (res1, res2) = vol.execute(action::EXAMINE_NEXT, args2(0, fib_bptr), &mut mem);
            if res2 == err::NO_MORE_ENTRIES {
                assert_eq!(res1, DOSFALSE);
                break;
            }
            assert_eq!((res1, res2), (DOSTRUE, 0));
            let fib = 0x4000;
            let len = mem.0[fib + 8] as usize;
            names.push(mem.0[fib + 9..fib + 9 + len].to_vec());
        }
        let expected: Vec<Vec<u8>> = vec![
            b"readme.txt".to_vec(),
            b"sub".to_vec(),
            vec![0xE9, b'd', b'i', b't', b'.', b't', b'x', b't'],
            b"secret.txt".to_vec(),
            b"big.dat".to_vec(),
        ];
        assert_eq!(names.len(), expected.len(), "every root entry seen once");
        for name in &expected {
            assert_eq!(names.iter().filter(|n| *n == name).count(), 1, "{name:?}");
        }
    }

    #[test]
    fn findinput_read_seek_end() {
        let mut vol = open_ro();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"big.dat");
        let (res1, handle) = vol.execute(action::FINDINPUT, args3(0, 0, name_bptr), &mut mem);
        // RES1 is the FIND* success discriminator -- pinned here because
        // the first revision left it 0 on success, which forced a caller to
        // tell a handle from an error by its value, and handle 205 is also
        // an error code.
        assert_eq!(res1, DOSTRUE);
        assert_ne!(handle, 0);

        // A read spanning multiple internal (512-byte) FFS blocks.
        let buf_addr = 0x8000u32;
        let (n, res2) = vol.execute(
            action::READ,
            args3(handle, buf_addr, BIG_FILE_LEN as u32),
            &mut mem,
        );
        assert_eq!(res2, 0);
        assert_eq!(n as usize, BIG_FILE_LEN);
        assert!(
            mem.0[buf_addr as usize..buf_addr as usize + BIG_FILE_LEN]
                .iter()
                .all(|&b| b == 0x5A)
        );

        // SEEK, all three modes: absolute (OFFSET_BEGINNING = -1),
        // relative (OFFSET_CURRENT = 0), and from the end
        // (OFFSET_END = 1).
        let (old, res2) = vol.execute(
            action::SEEK,
            args3(handle, 10, 0xFFFF_FFFF /* -1 */),
            &mut mem,
        );
        assert_eq!(res2, 0);
        assert_eq!(old, BIG_FILE_LEN as u32);
        let (old, res2) = vol.execute(action::SEEK, args3(handle, 5, 0), &mut mem);
        assert_eq!(res2, 0);
        assert_eq!(old, 10);
        let (old, res2) = vol.execute(action::SEEK, args3(handle, 0, 1), &mut mem);
        assert_eq!(res2, 0);
        assert_eq!(old, 15);

        let (res1, res2) = vol.execute(action::END, args1(handle), &mut mem);
        assert_eq!((res1, res2), (DOSTRUE, 0));
    }

    #[test]
    fn findoutput_write_then_read_back() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"new.txt");
        let (_, handle) = vol.execute(action::FINDOUTPUT, args3(0, 0, name_bptr), &mut mem);
        assert_ne!(handle, 0);

        let data = b"written through pktvol";
        let buf_addr = 0x9000u32;
        mem.0[buf_addr as usize..buf_addr as usize + data.len()].copy_from_slice(data);
        let (n, res2) = vol.execute(
            action::WRITE,
            args3(handle, buf_addr, data.len() as u32),
            &mut mem,
        );
        assert_eq!(res2, 0);
        assert_eq!(n as usize, data.len());
        vol.execute(action::END, args1(handle), &mut mem);

        let name_bptr = put_bstr(&mut mem, 0x2100, b"new.txt");
        let (_, handle) = vol.execute(action::FINDINPUT, args3(0, 0, name_bptr), &mut mem);
        assert_ne!(handle, 0);
        let read_addr = 0xA000u32;
        let (n, res2) = vol.execute(
            action::READ,
            args3(handle, read_addr, data.len() as u32),
            &mut mem,
        );
        assert_eq!(res2, 0);
        assert_eq!(n as usize, data.len());
        assert_eq!(
            &mem.0[read_addr as usize..read_addr as usize + data.len()],
            data
        );
    }

    #[test]
    fn delete_object_removes_entry() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let (res1, res2) = vol.execute(action::DELETE_OBJECT, args2(0, name_bptr), &mut mem);
        assert_eq!((res1, res2), (DOSTRUE, 0));
        let name_bptr = put_bstr(&mut mem, 0x2100, b"readme.txt");
        let (res1, res2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!((res1, res2), (DOSFALSE, err::OBJECT_NOT_FOUND));
    }

    #[test]
    fn rename_object_moves_and_renames() {
        let mut vol = open_rw();
        let mut mem = ram();
        let src = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let dst = put_bstr(&mut mem, 0x2100, b"renamed.txt");
        let (res1, res2) = vol.execute(action::RENAME_OBJECT, args4(0, src, 0, dst), &mut mem);
        assert_eq!((res1, res2), (DOSTRUE, 0));
        let old = put_bstr(&mut mem, 0x2200, b"readme.txt");
        assert_eq!(
            vol.execute(action::LOCATE_OBJECT, args3(0, old, 0), &mut mem)
                .1,
            err::OBJECT_NOT_FOUND
        );
        let new = put_bstr(&mut mem, 0x2300, b"renamed.txt");
        assert_eq!(
            vol.execute(action::LOCATE_OBJECT, args3(0, new, 0), &mut mem)
                .1,
            0
        );
    }

    #[test]
    fn create_dir_action() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"newdir");
        let (res1, res2) = vol.execute(action::CREATE_DIR, args2(0, name_bptr), &mut mem);
        assert_eq!(res2, 0);
        assert_ne!(res1, 0);
        let (r1, r2) = vol.execute(action::EXAMINE_OBJECT, args2(res1, 0x3000 / 4), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
        let dir_entry_type = i32::from_be_bytes(mem.0[0x3004..0x3008].try_into().unwrap());
        assert_eq!(dir_entry_type, amiga_ffs::ST_USERDIR);
    }

    #[test]
    fn set_protect_and_comment_then_examine() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let (res1, _) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_ne!(res1, 0);

        let name_bptr = put_bstr(&mut mem, 0x2100, b"readme.txt");
        let (r1, r2) = vol.execute(
            action::SET_PROTECT,
            args4(0, 0, name_bptr, amiga_ffs::meta::FIBF_ARCHIVE),
            &mut mem,
        );
        assert_eq!((r1, r2), (DOSTRUE, 0));

        let comment_bptr = put_bstr(&mut mem, 0x2200, b"set via pktvol");
        let name_bptr = put_bstr(&mut mem, 0x2300, b"readme.txt");
        let (r1, r2) = vol.execute(
            action::SET_COMMENT,
            args4(0, 0, name_bptr, comment_bptr),
            &mut mem,
        );
        assert_eq!((r1, r2), (DOSTRUE, 0));

        let (r1, r2) = vol.execute(action::EXAMINE_OBJECT, args2(res1, 0x4000 / 4), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
        let fib = 0x4000;
        let protection = u32::from_be_bytes(mem.0[fib + 116..fib + 120].try_into().unwrap());
        assert_eq!(protection, amiga_ffs::meta::FIBF_ARCHIVE);
        let clen = mem.0[fib + 144] as usize;
        assert_eq!(&mem.0[fib + 145..fib + 145 + clen], b"set via pktvol");
    }

    #[test]
    fn disk_info_is_sane() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (res1, res2) = vol.execute(action::DISK_INFO, args1(0x5000 / 4), &mut mem);
        assert_eq!((res1, res2), (DOSTRUE, 0));
        let info = 0x5000;
        let num_blocks = u32::from_be_bytes(mem.0[info + 12..info + 16].try_into().unwrap());
        let bytes_per_block = u32::from_be_bytes(mem.0[info + 20..info + 24].try_into().unwrap());
        let disk_type = u32::from_be_bytes(mem.0[info + 24..info + 28].try_into().unwrap());
        assert_eq!(num_blocks, BLOCKS as u32);
        assert_eq!(bytes_per_block, BLOCK_SIZE as u32);
        assert_eq!(disk_type, Variant::Ffs.dostype());
    }

    #[test]
    fn unknown_action_is_209() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (res1, res2) = vol.execute(0xFFFF_FFFF, [0; 7], &mut mem);
        assert_eq!((res1, res2), (DOSFALSE, err::ACTION_NOT_KNOWN));
    }

    #[test]
    fn unknown_handle_is_205() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (res1, res2) = vol.execute(action::FREE_LOCK, args1(0xDEAD_BEEF), &mut mem);
        assert_eq!((res1, res2), (DOSFALSE, err::OBJECT_NOT_FOUND));
    }

    #[test]
    fn read_only_volume_rejects_write() {
        let mut vol = open_ro();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"new.txt");
        let (_, res2) = vol.execute(action::FINDOUTPUT, args3(0, 0, name_bptr), &mut mem);
        assert_eq!(res2, err::WRITE_PROTECTED);
    }

    #[test]
    fn hostile_fib_pointer_fails_without_panic() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (res1, res2) = vol.execute(action::EXAMINE_OBJECT, args2(0, 0xFFFF_FFFF / 4), &mut mem);
        assert_eq!((res1, res2), (DOSFALSE, err::BAD_NUMBER));
    }

    #[test]
    fn hostile_bstr_at_end_of_ram_is_clipped_without_panic() {
        let mut vol = open_ro();
        let mut mem = ram();
        // A length byte claiming far more bytes than remain in RAM.
        let addr = RAM_SIZE as u32 - 4;
        mem.0[addr as usize] = 0xFF;
        let (res1, res2) = vol.execute(action::LOCATE_OBJECT, args3(0, addr / 4, 0), &mut mem);
        // Must not panic; whatever it resolved to (almost certainly
        // nothing), the result is a legal (RES1, RES2) pair.
        assert!(res1 == DOSFALSE || res1 != 0);
        assert!(res2 == 0 || res2 == err::OBJECT_NOT_FOUND || res2 == err::INVALID_COMPONENT_NAME);
    }

    /// DiskSpeed 4.2's Write test sequence: Open(MODE_OLDFILE) --
    /// ACTION_FINDINPUT -- then Seek(0, OFFSET_BEGINNING), then Write.
    /// MODE_OLDFILE is *not* read-only on AmigaDOS; treating it as such
    /// aborted DiskSpeed's whole PKT0: pass at the first Write test.
    #[test]
    fn findinput_handle_permits_write_like_mode_oldfile() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let (res1, handle) = vol.execute(action::FINDINPUT, args3(0, 0, name_bptr), &mut mem);
        assert_eq!(res1, DOSTRUE);
        // Seek to start (OFFSET_BEGINNING = -1).
        let (_, r2) = vol.execute(action::SEEK, args3(handle, 0, (-1i32) as u32), &mut mem);
        assert_eq!(r2, 0);
        // Write through the MODE_OLDFILE handle.
        let payload = b"OLDFILE-WRITE";
        mem.0[0x3000..0x3000 + payload.len()].copy_from_slice(payload);
        let (w, werr) = vol.execute(
            action::WRITE,
            args3(handle, 0x3000, payload.len() as u32),
            &mut mem,
        );
        assert_eq!(werr, 0, "write through FINDINPUT handle must succeed");
        assert_eq!(w as usize, payload.len());
        vol.execute(action::END, args1(handle), &mut mem);
    }

    // -- path syntax and the root lock -------------------------------------

    fn locate(vol: &mut FfsVolume, mem: &mut FakeMem, dir: u32, name: &[u8]) -> (u32, u32) {
        let bptr = put_bstr(mem, 0x2000, name);
        vol.execute(action::LOCATE_OBJECT, args3(dir, bptr, 0), mem)
    }

    fn examined_name(vol: &mut FfsVolume, mem: &mut FakeMem, lock: u32) -> Vec<u8> {
        let (r1, r2) = vol.execute(action::EXAMINE_OBJECT, args2(lock, 0x3000 / 4), mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
        let len = mem.0[0x3000 + 8] as usize;
        mem.0[0x3000 + 9..0x3000 + 9 + len].to_vec()
    }

    #[test]
    fn locking_the_root_gives_a_real_handle_not_the_failure_value() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (root, res2) = locate(&mut vol, &mut mem, 0, b"");
        assert_eq!(res2, 0);
        assert_ne!(root, 0);
        assert_eq!(examined_name(&mut vol, &mut mem, root), b"TestVol");
        let (via_colon, _) = locate(&mut vol, &mut mem, 0, b":");
        assert_ne!(via_colon, 0);
    }

    #[test]
    fn parent_of_a_top_level_entry_is_the_root_and_of_the_root_is_nothing() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (sub, _) = locate(&mut vol, &mut mem, 0, b"sub");
        let (parent, res2) = vol.execute(action::PARENT, args1(sub), &mut mem);
        assert_eq!(res2, 0);
        assert_ne!(parent, 0, "the root is a lock, not 'no parent'");
        assert_eq!(examined_name(&mut vol, &mut mem, parent), b"TestVol");
        assert_eq!(vol.execute(action::PARENT, args1(parent), &mut mem), (0, 0));
    }

    #[test]
    fn a_leading_slash_is_a_hop_to_the_parent_and_a_double_slash_is_one_too() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (sub, _) = locate(&mut vol, &mut mem, 0, b"sub");
        let (up, res2) = locate(&mut vol, &mut mem, sub, b"/readme.txt");
        assert_eq!(res2, 0);
        assert_eq!(examined_name(&mut vol, &mut mem, up), b"readme.txt");
        let (beside, res2) = locate(&mut vol, &mut mem, 0, b"sub//readme.txt");
        assert_eq!(res2, 0);
        assert_eq!(examined_name(&mut vol, &mut mem, beside), b"readme.txt");
        let (_, res2) = locate(&mut vol, &mut mem, 0, b"/");
        assert_eq!(
            res2,
            err::OBJECT_NOT_FOUND,
            "the root has no parent to hop to"
        );
    }

    #[test]
    fn a_file_in_the_middle_of_a_path_is_the_wrong_type() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (_, res2) = locate(&mut vol, &mut mem, 0, b"readme.txt/x");
        assert_eq!(res2, err::OBJECT_WRONG_TYPE);
    }

    // -- objects in use, protection, seeking ---------------------------------

    fn open_input(vol: &mut FfsVolume, mem: &mut FakeMem, name: &[u8]) -> (u32, u32) {
        let bptr = put_bstr(mem, 0x2400, name);
        vol.execute(action::FINDINPUT, args3(0, 0, bptr), mem)
    }

    fn delete(vol: &mut FfsVolume, mem: &mut FakeMem, name: &[u8]) -> (u32, u32) {
        let bptr = put_bstr(mem, 0x2500, name);
        vol.execute(action::DELETE_OBJECT, args2(0, bptr), mem)
    }

    #[test]
    fn an_object_held_by_a_lock_or_an_open_file_is_not_deleted_or_renamed() {
        let mut vol = open_rw();
        let mut mem = ram();
        let (lock, res2) = locate(&mut vol, &mut mem, 0, b"sub");
        assert_eq!(res2, 0);
        assert_eq!(
            delete(&mut vol, &mut mem, b"sub"),
            (DOSFALSE, err::OBJECT_IN_USE)
        );
        vol.execute(action::FREE_LOCK, args1(lock), &mut mem);

        let (ok, handle) = open_input(&mut vol, &mut mem, b"readme.txt");
        assert_eq!(ok, DOSTRUE);
        assert_eq!(
            delete(&mut vol, &mut mem, b"readme.txt"),
            (DOSFALSE, err::OBJECT_IN_USE)
        );
        let src = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let dst = put_bstr(&mut mem, 0x2100, b"moved.txt");
        assert_eq!(
            vol.execute(action::RENAME_OBJECT, args4(0, src, 0, dst), &mut mem),
            (DOSFALSE, err::OBJECT_IN_USE),
            "a rename would leave the handle writing to the wrong name"
        );
        vol.execute(action::END, args1(handle), &mut mem);
        assert_eq!(delete(&mut vol, &mut mem, b"readme.txt"), (DOSTRUE, 0));
    }

    #[test]
    fn a_delete_protected_file_is_not_deleted() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let (r1, _) = vol.execute(
            action::SET_PROTECT,
            args4(0, 0, name, amiga_ffs::meta::FIBF_DELETE),
            &mut mem,
        );
        assert_eq!(r1, DOSTRUE);
        assert_eq!(
            delete(&mut vol, &mut mem, b"readme.txt"),
            (DOSFALSE, err::DELETE_PROTECTED)
        );
    }

    #[test]
    fn a_write_protected_file_is_not_opened_for_output() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"readme.txt");
        vol.execute(
            action::SET_PROTECT,
            args4(0, 0, name, amiga_ffs::meta::FIBF_WRITE),
            &mut mem,
        );
        let bptr = put_bstr(&mut mem, 0x2400, b"readme.txt");
        for which in [action::FINDOUTPUT, action::FINDUPDATE] {
            assert_eq!(
                vol.execute(which, args3(0, 0, bptr), &mut mem),
                (DOSFALSE, err::WRITE_PROTECTED_FILE)
            );
        }
        // Reading it is not affected.
        assert_eq!(open_input(&mut vol, &mut mem, b"readme.txt").0, DOSTRUE);
    }

    #[test]
    fn seeking_outside_the_file_is_an_error_and_leaves_the_position() {
        let mut vol = open_ro();
        let mut mem = ram();
        let (_, h) = open_input(&mut vol, &mut mem, b"readme.txt");
        let size = b"hello, pktvol".len() as u32;
        let seek = |vol: &mut FfsVolume, mem: &mut FakeMem, off: i32, mode: i32| {
            vol.execute(action::SEEK, args3(h, off as u32, mode as u32), mem)
        };
        assert_eq!(
            seek(&mut vol, &mut mem, size as i32 + 1, -1),
            (READ_WRITE_ERROR, err::SEEK_ERROR)
        );
        assert_eq!(
            seek(&mut vol, &mut mem, -1, -1),
            (READ_WRITE_ERROR, err::SEEK_ERROR)
        );
        // Both ends are inside the file, and the position was never moved.
        assert_eq!(seek(&mut vol, &mut mem, size as i32, -1), (0, 0));
        assert_eq!(seek(&mut vol, &mut mem, 0, 1), (size, 0));
    }

    #[test]
    fn shrinking_a_file_does_not_leave_the_position_past_its_end() {
        let mut vol = open_rw();
        let mut mem = ram();
        let bptr = put_bstr(&mut mem, 0x2400, b"readme.txt");
        let (_, h) = vol.execute(action::FINDUPDATE, args3(0, 0, bptr), &mut mem);
        vol.execute(action::SEEK, args3(h, 0, 1), &mut mem); // to the end
        let (new_size, res2) =
            vol.execute(action::SET_FILE_SIZE, args3(h, 4, -1i32 as u32), &mut mem);
        assert_eq!((new_size, res2), (4, 0));
        let (old, _) = vol.execute(action::SEEK, args3(h, 0, 0), &mut mem);
        assert_eq!(old, 4, "the position was brought back to the new end");
    }

    #[test]
    fn deleting_each_entry_while_examining_a_directory_does_not_skip_any() {
        let mut vol = open_rw();
        let mut mem = ram();
        let (lock, _) = locate(&mut vol, &mut mem, 0, b"");
        let fib = 0x3000 / 4;
        let (r, _) = vol.execute(action::EXAMINE_OBJECT, args2(lock, fib), &mut mem);
        assert_eq!(r, DOSTRUE);
        let mut deleted = 0;
        loop {
            let (r1, r2) = vol.execute(action::EXAMINE_NEXT, args2(lock, fib), &mut mem);
            if r1 == DOSFALSE {
                assert_eq!(r2, err::NO_MORE_ENTRIES);
                break;
            }
            let len = mem.0[0x3000 + 8] as usize;
            let name = mem.0[0x3000 + 9..0x3000 + 9 + len].to_vec();
            let (r1, r2) = delete(&mut vol, &mut mem, &name);
            // The directory with a file in it is refused, as it should be;
            // everything else goes.
            assert!(
                (r1, r2) == (DOSTRUE, 0) || (r1, r2) == (DOSFALSE, 216),
                "{:?}: {r1:#x} {r2}",
                String::from_utf8_lossy(&name)
            );
            deleted += 1;
        }
        assert_eq!(
            deleted, 5,
            "every entry of the root was visited, none skipped"
        );
    }

    #[test]
    fn disk_info_saturates_what_a_32_bit_field_cannot_hold() {
        let mut info = [0u8; INFO_DATA_SIZE as usize];
        fill_info_data(&mut info, 1 << 33, (1 << 32) + 5, 512, 0x444F5301, true);
        assert_eq!(
            u32::from_be_bytes(info[12..16].try_into().unwrap()),
            u32::MAX
        );
        assert_eq!(
            u32::from_be_bytes(info[16..20].try_into().unwrap()),
            u32::MAX
        );
    }

    // -- ACTION_RENAME_DISK -----------------------------------------------

    #[test]
    fn rename_disk_changes_the_volume_name_the_root_reports() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"Renamed");
        assert_eq!(
            vol.execute(action::RENAME_DISK, args1(name), &mut mem),
            (DOSTRUE, 0)
        );
        assert_eq!(vol.name(), b"Renamed");
        let (root, _) = locate(&mut vol, &mut mem, 0, b"");
        assert_eq!(examined_name(&mut vol, &mut mem, root), b"Renamed");
    }

    #[test]
    fn rename_disk_is_refused_on_a_read_only_or_inhibited_volume_or_with_no_name() {
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"Renamed");
        assert_eq!(
            open_ro().execute(action::RENAME_DISK, args1(name), &mut mem),
            (DOSFALSE, err::WRITE_PROTECTED)
        );
        let mut vol = open_rw();
        let empty = put_bstr(&mut mem, 0x2100, b"");
        assert_eq!(
            vol.execute(action::RENAME_DISK, args1(empty), &mut mem),
            (DOSFALSE, err::INVALID_COMPONENT_NAME)
        );
        vol.execute(action::INHIBIT, args1(1), &mut mem);
        assert_eq!(
            vol.execute(action::RENAME_DISK, args1(name), &mut mem),
            (DOSFALSE, err::NOT_A_DOS_DISK)
        );
    }

    // -- the disk and memory seams --------------------------------------

    #[test]
    fn a_write_protected_disk_mounts_read_only_whatever_was_asked() {
        let disk = MemBlockDevice::from_bytes(build_test_volume(), true);
        let mut vol = FfsVolume::open(Rc::new(RefCell::new(disk)), true, None).unwrap();
        assert!(!vol.writable());
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"new");
        let (res1, res2) = vol.execute(action::CREATE_DIR, args3(0, name, 0), &mut mem);
        assert_eq!((res1, res2), (DOSFALSE, err::WRITE_PROTECTED));
    }

    #[test]
    fn the_volume_name_comes_from_the_root_block() {
        assert_eq!(open_ro().name(), b"TestVol");
    }

    #[test]
    fn a_write_reaches_the_shared_disk_the_guest_reads_raw() {
        let disk = Rc::new(RefCell::new(MemBlockDevice::from_bytes(
            build_test_volume(),
            false,
        )));
        let before = disk.borrow().bytes().to_vec();
        let mut vol = FfsVolume::open(disk.clone(), true, None).unwrap();
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"fresh");
        let (res1, _) = vol.execute(action::CREATE_DIR, args3(0, name, 0), &mut mem);
        assert_ne!(res1, DOSFALSE);
        vol.execute(action::FLUSH, [0; 7], &mut mem);
        assert_ne!(disk.borrow().bytes(), &before[..]);
    }

    #[test]
    fn guest_memory_over_the_runtime_memory_refuses_what_is_not_mapped() {
        use crate::memory::FlatMemory;
        let mut mem = FlatMemory::new(0x1000);
        assert!(GuestMemory::write_bytes(&mut mem, 0x100, b"abc"));
        assert_eq!(
            GuestMemory::read_bytes(&mem, 0x100, 3).as_deref(),
            Some(&b"abc"[..])
        );
        assert!(!GuestMemory::write_bytes(&mut mem, 0xFFF, b"ab"));
        assert_eq!(GuestMemory::read_bytes(&mem, 0xFFF, 2), None);
        assert_eq!(GuestMemory::read_bytes(&mem, u32::MAX, 2), None);
    }

    // -- ACTION_INHIBIT / ACTION_FORMAT --

    #[test]
    fn inhibit_format_uninhibit_cycle_yields_empty_named_volume() {
        let mut vol = open_rw();
        let mut mem = ram();

        // Sanity: the volume isn't empty before formatting -- readme.txt
        // is one of `build_test_volume`'s fixtures.
        let name_bptr = put_bstr(&mut mem, 0x1000, b"readme.txt");
        let (r1, r2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!(
            (r2, r1 != 0),
            (0, true),
            "fixture readme.txt should exist pre-format"
        );

        let (r1, r2) = vol.execute(action::INHIBIT, args1(1), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));

        let name_bptr = put_bstr(&mut mem, 0x2000, b"TestVol");
        let dostype = Variant::Ffs.dostype();
        let (r1, r2) = vol.execute(action::FORMAT, args2(name_bptr, dostype), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));

        let (r1, r2) = vol.execute(action::INHIBIT, args1(0), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));

        // The volume is now empty: the old fixture file is gone.
        let name_bptr = put_bstr(&mut mem, 0x1000, b"readme.txt");
        let (r1, r2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::OBJECT_NOT_FOUND));

        // The root now reports the freshly formatted name.
        let fib_bptr = 0x3000 / 4;
        let (r1, r2) = vol.execute(action::EXAMINE_OBJECT, args2(0, fib_bptr), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
        let fib = 0x3000;
        let len = mem.0[fib + 8] as usize;
        assert_eq!(&mem.0[fib + 9..fib + 9 + len], b"TestVol");

        // Root has no children.
        let fib_bptr2 = 0x4000 / 4;
        let (r1, r2) = vol.execute(action::EXAMINE_NEXT, args2(0, fib_bptr2), &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::NO_MORE_ENTRIES));
    }

    #[test]
    fn inhibit_invalidates_open_handles() {
        let mut vol = open_rw();
        let mut mem = ram();

        let name_bptr = put_bstr(&mut mem, 0x1000, b"readme.txt");
        let (lock, r2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!(r2, 0);
        assert_ne!(lock, 0);

        let (r1, r2) = vol.execute(action::INHIBIT, args1(1), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
        let (r1, r2) = vol.execute(action::INHIBIT, args1(0), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));

        // The lock handed out before INHIBIT no longer resolves.
        let fib_bptr = 0x2000 / 4;
        let (r1, r2) = vol.execute(action::EXAMINE_OBJECT, args2(lock, fib_bptr), &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::OBJECT_NOT_FOUND));
    }

    #[test]
    fn format_outside_inhibit_is_refused() {
        let mut vol = open_rw();
        let mut mem = ram();
        let name_bptr = put_bstr(&mut mem, 0x1000, b"TestVol");
        let (r1, r2) = vol.execute(
            action::FORMAT,
            args2(name_bptr, Variant::Ffs.dostype()),
            &mut mem,
        );
        assert_eq!((r1, r2), (DOSFALSE, err::OBJECT_IN_USE));
    }

    #[test]
    fn inhibited_state_rejects_ordinary_actions_but_not_the_exempt_ones() {
        let mut vol = open_rw();
        let mut mem = ram();

        let (r1, r2) = vol.execute(action::INHIBIT, args1(1), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));

        let name_bptr = put_bstr(&mut mem, 0x1000, b"readme.txt");
        let (r1, r2) = vol.execute(action::LOCATE_OBJECT, args3(0, name_bptr, 0), &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::NOT_A_DOS_DISK));

        // IS_FILESYSTEM and DISK_INFO stay answerable while inhibited.
        let (r1, _) = vol.execute(action::IS_FILESYSTEM, args1(0), &mut mem);
        assert_eq!(r1, DOSTRUE);
        let info_bptr = 0x2000 / 4;
        let (r1, r2) = vol.execute(action::DISK_INFO, args1(info_bptr), &mut mem);
        assert_eq!((r1, r2), (DOSTRUE, 0));
    }

    #[test]
    fn a_read_only_volume_can_be_inhibited_but_not_formatted() {
        let mut vol = open_ro();
        let mut mem = ram();
        assert_eq!(
            vol.execute(action::INHIBIT, args1(1), &mut mem),
            (DOSTRUE, 0)
        );
        let name = put_bstr(&mut mem, 0x2000, b"New");
        let (r1, r2) = vol.execute(action::FORMAT, args3(name, 0x444F5301, 0), &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::WRITE_PROTECTED));
        assert_eq!(
            vol.execute(action::INHIBIT, args1(0), &mut mem),
            (DOSTRUE, 0)
        );
    }

    // -- review fixes (issue #461) --

    impl amiga_rdb::BlockSink for MemMedium {
        type Error = std::convert::Infallible;
        fn block_size(&self) -> usize {
            self.block_size
        }
        fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), Self::Error> {
            amiga_ffs::BlockSink::write_block(self, lba, buf)
        }
        fn block_count(&self) -> Option<u64> {
            amiga_ffs::BlockSink::block_count(self)
        }
    }

    #[test]
    fn a_partition_is_named_without_regard_to_case() {
        const DISK_BLOCKS: u64 = 16384;
        let mut medium = MemMedium::new(DISK_BLOCKS, BLOCK_SIZE);
        amiga_rdb::RdbBuilder::for_size(DISK_BLOCKS * BLOCK_SIZE as u64, BLOCK_SIZE)
            .unwrap()
            .partition(
                amiga_rdb::PartitionSpec::by_size(1 << 20)
                    .named("DH1")
                    .dos_type(Variant::Ffs.dostype()),
            )
            .build(&mut medium)
            .unwrap();
        let open = |name: &str| {
            let disk = MemBlockDevice::from_bytes(medium.data.clone(), false);
            FfsVolume::open(Rc::new(RefCell::new(disk)), false, Some(name)).err()
        };
        // The partition holds no filesystem, so finding it is failing to
        // read one, not failing to find the partition.
        for name in ["DH1", "dh1", "Dh1"] {
            assert!(
                matches!(open(name), Some(OpenError::Ffs(_))),
                "{name} names the partition"
            );
        }
        assert!(matches!(open("DH2"), Some(OpenError::PartitionNotFound(_))));
    }

    /// `fib_NumBlocks` of `name` in the root, as `EXAMINE_OBJECT` gives it.
    fn examined_num_blocks(vol: &mut FfsVolume, mem: &mut FakeMem, name: &[u8]) -> u32 {
        let (lock, res2) = locate(vol, mem, 0, name);
        assert_eq!(res2, 0);
        let (res1, _) = vol.execute(action::EXAMINE_OBJECT, args2(lock, 0x4000 / 4), mem);
        assert_eq!(res1, DOSTRUE);
        u32::from_be_bytes(mem.0[0x4000 + 128..0x4000 + 132].try_into().unwrap())
    }

    #[test]
    fn num_blocks_worked_out_from_the_length_is_what_the_chain_holds() {
        // Sizes around each boundary: an empty file, one that fills its
        // last block, and ones either side of the 72 data blocks a header
        // points at before an extension block is needed.
        for variant in [Variant::Ffs, Variant::Ofs] {
            let per_block = if variant.is_ffs() { 512 } else { 488 };
            let sizes = [
                0,
                1,
                per_block,
                per_block + 1,
                72 * per_block,
                72 * per_block + 1,
                144 * per_block,
                144 * per_block + 1,
            ];
            let opts = FormatOptions::new(variant, BLOCKS, b"Counted");
            let mut pop = Populator::new(MemMedium::new(BLOCKS, BLOCK_SIZE), &opts).unwrap();
            let root = pop.root_lba();
            for (i, size) in sizes.iter().enumerate() {
                let name = format!("f{i}");
                pop.create_file(root, name.as_bytes(), &Metadata::new(), &vec![7u8; *size])
                    .unwrap();
            }
            let disk = MemBlockDevice::from_bytes(pop.finish().unwrap().data, false);
            let mut vol = FfsVolume::open(Rc::new(RefCell::new(disk)), false, None).unwrap();
            let mut mem = ram();
            for (i, size) in sizes.iter().enumerate() {
                let name = format!("f{i}");
                let root_lba = vol.volume().root_lba();
                let entry = vol
                    .volume()
                    .lookup(root_lba, name.as_bytes())
                    .unwrap()
                    .unwrap();
                let chain = vol.volume().file_chain(entry.lba).unwrap();
                assert_eq!(
                    examined_num_blocks(&mut vol, &mut mem, name.as_bytes()),
                    (chain.blocks.len() + chain.extensions.len() + 1) as u32,
                    "{variant:?}, {size} bytes"
                );
            }
        }
    }

    #[test]
    fn a_read_sees_what_another_handle_wrote_after_it_first_read() {
        let mut vol = open_rw();
        let mut mem = ram();
        let (_, reader) = open_input(&mut vol, &mut mem, b"readme.txt");
        let (_, writer) = open_input(&mut vol, &mut mem, b"readme.txt");
        // The reader walks the file's chain, and keeps it.
        let (n, _) = vol.execute(action::READ, args3(reader, 0x9000, 5), &mut mem);
        assert_eq!(n, 5);
        // The writer makes the file several blocks longer.
        let grown = vec![b'x'; 3000];
        mem.0[0xA000..0xA000 + grown.len()].copy_from_slice(&grown);
        let (n, res2) = vol.execute(
            action::WRITE,
            args3(writer, 0xA000, grown.len() as u32),
            &mut mem,
        );
        assert_eq!((n, res2), (3000, 0));
        // The reader goes on into the new blocks.
        let (n, res2) = vol.execute(action::READ, args3(reader, 0x9000, 4000), &mut mem);
        assert_eq!((n, res2), (2995, 0));
        assert!(mem.0[0x9000..0x9000 + 2995].iter().all(|&b| b == b'x'));
        // And a SetFileSize through one handle is seen by a Seek of the other.
        let (size, _) = vol.execute(
            action::SET_FILE_SIZE,
            args3(writer, 10, -1i32 as u32),
            &mut mem,
        );
        assert_eq!(size, 10);
        assert_eq!(
            vol.execute(action::SEEK, args3(reader, 11, -1i32 as u32), &mut mem),
            (READ_WRITE_ERROR, err::SEEK_ERROR),
            "11 is past the new end, though not the old one"
        );
    }

    #[test]
    fn a_read_or_write_on_a_handle_that_is_gone_is_an_error_not_a_count() {
        let mut vol = open_rw();
        let mut mem = ram();
        let (_, handle) = open_input(&mut vol, &mut mem, b"readme.txt");
        // INHIBIT and back drops every handle.
        vol.execute(action::INHIBIT, args1(1), &mut mem);
        vol.execute(action::INHIBIT, args1(0), &mut mem);
        for which in [action::READ, action::WRITE] {
            assert_eq!(
                vol.execute(which, args3(handle, 0x9000, 4), &mut mem),
                (READ_WRITE_ERROR, err::OBJECT_NOT_FOUND)
            );
        }
    }

    #[test]
    fn a_read_only_volume_opens_an_existing_file_for_update_and_refuses_the_write() {
        let mut vol = open_ro();
        let mut mem = ram();
        let name = put_bstr(&mut mem, 0x2000, b"readme.txt");
        let (res1, handle) = vol.execute(action::FINDUPDATE, args3(0, 0, name), &mut mem);
        assert_eq!(res1, DOSTRUE);
        let (n, res2) = vol.execute(action::READ, args3(handle, 0x9000, 5), &mut mem);
        assert_eq!((n, res2), (5, 0));
        assert_eq!(&mem.0[0x9000..0x9005], b"hello");
        assert_eq!(
            vol.execute(action::WRITE, args3(handle, 0x9000, 5), &mut mem),
            (READ_WRITE_ERROR, err::WRITE_PROTECTED)
        );
        assert_eq!(
            vol.execute(
                action::SET_FILE_SIZE,
                args3(handle, 0, -1i32 as u32),
                &mut mem
            ),
            (READ_WRITE_ERROR, err::WRITE_PROTECTED)
        );
        // A file that is not there would have to be created.
        let name = put_bstr(&mut mem, 0x2100, b"absent.txt");
        assert_eq!(
            vol.execute(action::FINDUPDATE, args3(0, 0, name), &mut mem),
            (DOSFALSE, err::WRITE_PROTECTED)
        );
    }

    // -- links ---------------------------------------------------------

    fn put_cstr(mem: &mut FakeMem, addr: u32, s: &[u8]) -> u32 {
        mem.0[addr as usize..addr as usize + s.len()].copy_from_slice(s);
        mem.0[addr as usize + s.len()] = 0;
        addr
    }

    /// `MakeLink`: a soft link `name` -> `target`, from the root.
    fn soft_link(vol: &mut FfsVolume, mem: &mut FakeMem, name: &[u8], target: &[u8]) -> (u32, u32) {
        let n = put_bstr(mem, 0x2000, name);
        let t = put_cstr(mem, 0x2100, target);
        vol.execute(action::MAKE_LINK, [0, n, t, 1, 0, 0, 0], mem)
    }

    /// The contents of the file `path` names, by `FINDINPUT` and `READ`.
    fn contents(vol: &mut FfsVolume, mem: &mut FakeMem, path: &[u8]) -> Result<Vec<u8>, u32> {
        let n = put_bstr(mem, 0x2200, path);
        let (res1, handle) = vol.execute(action::FINDINPUT, args3(0, 0, n), mem);
        if res1 != DOSTRUE {
            return Err(handle);
        }
        let (len, res2) = vol.execute(action::READ, args3(handle, 0x9000, 256), mem);
        assert_eq!(res2, 0);
        vol.execute(action::END, args1(handle), mem);
        Ok(mem.0[0x9000..0x9000 + len as usize].to_vec())
    }

    #[test]
    fn a_soft_link_is_followed_from_its_own_directory() {
        let mut vol = open_rw();
        let mut mem = ram();
        // `sub/nested.txt` seen through a link made beside it.
        let n = put_bstr(&mut mem, 0x2000, b"sub/via");
        let t = put_cstr(&mut mem, 0x2100, b"nested.txt");
        assert_eq!(
            vol.execute(action::MAKE_LINK, [0, n, t, 1, 0, 0, 0], &mut mem),
            (DOSTRUE, 0)
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"sub/via").unwrap(),
            b"nested content"
        );
    }

    #[test]
    fn a_soft_link_to_the_root_or_to_this_volume_by_name_is_followed() {
        let mut vol = open_rw();
        vol.set_mount_name("DH0");
        let mut mem = ram();
        for (i, target) in [
            &b":readme.txt"[..],
            b"DH0:readme.txt",
            b"testvol:readme.txt",
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("l{i}");
            assert_eq!(
                soft_link(&mut vol, &mut mem, name.as_bytes(), target),
                (DOSTRUE, 0)
            );
            assert_eq!(
                contents(&mut vol, &mut mem, name.as_bytes()).unwrap(),
                b"hello, pktvol",
                "{}",
                String::from_utf8_lossy(target)
            );
        }
    }

    #[test]
    fn a_soft_link_in_the_middle_of_a_path_is_followed() {
        let mut vol = open_rw();
        let mut mem = ram();
        assert_eq!(soft_link(&mut vol, &mut mem, b"dir", b"sub"), (DOSTRUE, 0));
        assert_eq!(
            contents(&mut vol, &mut mem, b"dir/nested.txt").unwrap(),
            b"nested content"
        );
    }

    #[test]
    fn a_soft_link_to_another_volume_is_not_found_and_a_loop_ends() {
        let mut vol = open_rw();
        let mut mem = ram();
        assert_eq!(
            soft_link(&mut vol, &mut mem, b"far", b"Work:readme.txt"),
            (DOSTRUE, 0)
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"far"),
            Err(err::OBJECT_NOT_FOUND)
        );
        soft_link(&mut vol, &mut mem, b"a", b"b");
        soft_link(&mut vol, &mut mem, b"b", b"a");
        assert_eq!(
            contents(&mut vol, &mut mem, b"a"),
            Err(err::TOO_MANY_LEVELS)
        );
    }

    #[test]
    fn a_hard_link_is_the_file_it_names() {
        let mut vol = open_rw();
        let mut mem = ram();
        let target = put_bstr(&mut mem, 0x2300, b"readme.txt");
        let (lock, _) = vol.execute(action::LOCATE_OBJECT, args3(0, target, 0), &mut mem);
        let n = put_bstr(&mut mem, 0x2000, b"sub/hard");
        assert_eq!(
            vol.execute(action::MAKE_LINK, [0, n, lock, 0, 0, 0, 0], &mut mem),
            (DOSTRUE, 0)
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"sub/hard").unwrap(),
            b"hello, pktvol"
        );
        // Listed as a link, under its own name.
        let sub = put_bstr(&mut mem, 0x2400, b"sub");
        let (dir, _) = vol.execute(action::LOCATE_OBJECT, args3(0, sub, 0), &mut mem);
        vol.execute(action::EXAMINE_OBJECT, args2(dir, 0x3000 / 4), &mut mem);
        let mut seen = None;
        loop {
            let (r1, _) = vol.execute(action::EXAMINE_NEXT, args2(dir, 0x3000 / 4), &mut mem);
            if r1 != DOSTRUE {
                break;
            }
            let ty = i32::from_be_bytes(mem.0[0x3004..0x3008].try_into().unwrap());
            let len = mem.0[0x3000 + 8] as usize;
            if &mem.0[0x3000 + 9..0x3000 + 9 + len] == b"hard" {
                seen = Some(ty);
            }
        }
        assert_eq!(seen, Some(amiga_ffs::ST_LINKFILE));
    }

    #[test]
    fn deleting_a_link_leaves_what_it_names() {
        let mut vol = open_rw();
        let mut mem = ram();
        soft_link(&mut vol, &mut mem, b"gone", b"readme.txt");
        let n = put_bstr(&mut mem, 0x2400, b"gone");
        assert_eq!(
            vol.execute(action::DELETE_OBJECT, args2(0, n), &mut mem),
            (DOSTRUE, 0)
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"readme.txt").unwrap(),
            b"hello, pktvol"
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"gone"),
            Err(err::OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn read_link_gives_the_stored_path_and_checks_the_buffer() {
        let mut vol = open_rw();
        let mut mem = ram();
        soft_link(&mut vol, &mut mem, b"l", b"sub/nested.txt");
        let p = put_cstr(&mut mem, 0x2400, b"l");
        let (len, res2) = vol.execute(action::READ_LINK, [0, p, 0x6000, 64, 0, 0, 0], &mut mem);
        assert_eq!((len, res2), (14, 0));
        assert_eq!(&mem.0[0x6000..0x600F], b"sub/nested.txt\0");
        // Too small for the path and its NUL.
        let (r1, r2) = vol.execute(action::READ_LINK, [0, p, 0x6000, 14, 0, 0, 0], &mut mem);
        assert_eq!((r1, r2), (0xFFFF_FFFE, err::LINE_TOO_LONG));
        // A file isn't a link.
        let f = put_cstr(&mut mem, 0x2500, b"readme.txt");
        let (r1, r2) = vol.execute(action::READ_LINK, [0, f, 0x6000, 64, 0, 0, 0], &mut mem);
        assert_eq!((r1, r2), (0xFFFF_FFFF, err::OBJECT_WRONG_TYPE));
    }

    #[test]
    fn links_are_refused_on_a_read_only_volume_and_to_a_directory_root() {
        let mut ro = open_ro();
        let mut mem = ram();
        assert_eq!(
            soft_link(&mut ro, &mut mem, b"l", b"x"),
            (DOSFALSE, err::WRITE_PROTECTED)
        );
        let mut vol = open_rw();
        // A hard link to the root has nothing to link to.
        let n = put_bstr(&mut mem, 0x2000, b"toroot");
        let (r1, r2) = vol.execute(action::MAKE_LINK, [0, n, 0, 0, 0, 0, 0], &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::OBJECT_WRONG_TYPE));
    }

    #[test]
    fn a_hard_link_to_a_directory_and_a_chain_of_sixteen_soft_links() {
        let mut vol = open_rw();
        let mut mem = ram();
        let sub = put_bstr(&mut mem, 0x2300, b"sub");
        let (lock, _) = vol.execute(action::LOCATE_OBJECT, args3(0, sub, 0), &mut mem);
        let n = put_bstr(&mut mem, 0x2000, b"dirlink");
        assert_eq!(
            vol.execute(action::MAKE_LINK, [0, n, lock, 0, 0, 0, 0], &mut mem),
            (DOSTRUE, 0)
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"dirlink/nested.txt").unwrap(),
            b"nested content"
        );
        // l1 -> readme.txt, l2 -> l1, ...: sixteen links resolve, seventeen don't.
        soft_link(&mut vol, &mut mem, b"l1", b"readme.txt");
        for i in 2..=17 {
            let name = format!("l{i}");
            let target = format!("l{}", i - 1);
            soft_link(&mut vol, &mut mem, name.as_bytes(), target.as_bytes());
        }
        assert_eq!(
            contents(&mut vol, &mut mem, b"l16").unwrap(),
            b"hello, pktvol"
        );
        assert_eq!(
            contents(&mut vol, &mut mem, b"l17"),
            Err(err::TOO_MANY_LEVELS)
        );
        let n = put_bstr(&mut mem, 0x2400, b"l17");
        let (r1, r2) = vol.execute(action::LOCATE_OBJECT, args3(0, n, 0), &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::TOO_MANY_LEVELS));
    }

    #[test]
    fn a_soft_link_path_too_long_for_the_disk_is_line_too_long() {
        let mut vol = open_rw();
        let mut mem = ram();
        let long = vec![b'a'; 700];
        let n = put_bstr(&mut mem, 0x2000, b"long");
        mem.0[0x4000..0x4000 + 700].copy_from_slice(&long);
        let (r1, r2) = vol.execute(action::MAKE_LINK, [0, n, 0x4000, 1, 0, 0, 0], &mut mem);
        assert_eq!((r1, r2), (DOSFALSE, err::LINE_TOO_LONG));
    }
}
