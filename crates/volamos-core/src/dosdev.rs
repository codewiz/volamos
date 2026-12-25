//! Volumes held on disk images, as `dos.library` sees them (issue #461).
//!
//! # Where this sits
//!
//! Every other volume in this runtime is a host directory, and
//! [`crate::dosfile`], [`crate::doslock`] and [`crate::vfs`] work in host
//! paths. A volume made from a disk image has none: its files are blocks of
//! a filesystem that [`crate::ffsvol::FfsVolume`] reads and writes. Rather
//! than rewrite the host-path layer around an abstraction both could
//! share, a device volume is handled beside it: each `dos.library` entry
//! point that takes a name or a lock first asks this module whether the
//! name or lock is a device volume's, and if so the call is turned into the
//! DosPacket the filesystem service executes and nothing else of the
//! host-path code runs.
//!
//! # Names, locks, files
//!
//! - A name is a device volume's when it starts with `NAME:` for a mounted
//!   volume, or has no volume part and the current directory is on one
//!   ([`DeviceState::cwd`]). A lock-relative name (the packet-level
//!   `LOCATE_OBJECT`) reaches here as the text
//!   [`crate::dosfile::DosState::combine_lock_path`] makes of the lock's
//!   path and the name, which the service's path walker reads the same way.
//! - A device lock is an ordinary guest `struct FileLock` made by
//!   [`DosState::new_lock`] (so it has the `fl_Task` port, shows in
//!   `NameFromLock` and is freed by `UnLock`), with an empty host path, and
//!   a [`DevLock`] beside it in [`DeviceState::locks`] naming the volume
//!   and the service's own handle. Its host path is one no host object can
//!   have ([`device_lock_host_path`]).
//! - A device file is a `struct FileHandle` made like any other, with a
//!   [`crate::dosfile::HostHandle::Device`] behind it.
//!
//! # The packet seam
//!
//! The service takes names, buffers and `FileInfoBlock`s from guest
//! memory, and a call from here has the guest's memory but not the service's
//! idea of an address in it. [`Scratch`] is a small memory of its own that
//! holds the one name, the `FileInfoBlock`, the `InfoData` or the data buffer
//! a call needs, and results are copied out of it. Nothing the guest
//! passes is trusted further than that copy. The service writes
//! `fib_FileName` and `fib_Comment` as BSTRs, as a filesystem handler does,
//! and `dos.library` turns them into C strings on the way out; so does
//! [`fib_out`].
//!
//! # Links
//!
//! A hard link is the object it names: the filesystem service resolves it
//! while walking a path, so `Lock`, `Open` and the rest see the target (a
//! listing still shows the link as one, under its own name). A soft link's
//! stored path is followed the same way, from the link's directory, from the
//! volume root (`:path`) or when it spells out this volume's own name or label
//! (`DH0:Tools/x`); a soft link to another volume or an assign is "object not
//! found", because the service can't reach anything outside its own disk, and
//! a chain of more than 16 links ends in `ERROR_TOO_MANY_LEVELS`. `MakeLink`
//! (hard needs both ends on the one volume) and `ReadLink` go to the service
//! as `ACTION_MAKE_LINK` and `ACTION_READ_LINK`. `DeleteFile` and `Rename`
//! act on the link itself, as they do on a real disk.
//!
//! # Calls that do not come here
//!
//! Not every `dos.library` entry point asks this module first:
//! `GetDeviceProc` and the notification calls, among others, still know only
//! host paths.
//! None of them may quietly answer for a host directory when asked about a
//! device volume, so two things make them fail instead, with
//! `ERROR_ACTION_NOT_KNOWN`, as a handler does for a packet it does not
//! implement:
//!
//! - [`crate::vfs::Vfs`] is told the device volumes' names and whether the
//!   current directory is on one ([`DosState::dev_sync_vfs`]), and refuses
//!   to resolve a name that is on one. Without that a relative name would
//!   resolve against the host directory the process was in before
//!   `CurrentDir` took it onto the image.
//! - A device lock's host path is [`device_lock_host_path`], which every
//!   host filesystem call refuses, so code that goes from a lock straight
//!   to the host fails as well.
//!
//! For the same reason a device volume may not take the name of a host
//! volume or assign ([`DosState::mount_device_volume`]): the calls above
//! would go on reaching the host one under the same name.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::dosfile::{DosState, HostHandle, MODE_NEWFILE, MODE_OLDFILE, MODE_READWRITE};
use crate::doslock::{ERROR_NO_MORE_ENTRIES, SHARED_LOCK};
use crate::dospattern::ERROR_LINE_TOO_LONG;
use crate::ffsvol::{DOSFALSE, DOSTRUE, FfsVolume, GuestMemory, PacketBackend, action, err};
use crate::guestmem::{GuestHeap, addr_from_bptr};
use crate::memory::AddressSpace;

/// A volume shared between a runtime and the nested ones its `System()` and
/// `Execute()` calls start: they have their own guest memory but one disk,
/// and the service's handles are plain numbers, so they can share it.
pub type SharedVolume = Rc<RefCell<FfsVolume>>;

/// One mounted device volume.
#[derive(Clone)]
pub struct DeviceVolume {
    /// The name it is reached by, without the colon.
    pub name: String,
    pub vol: SharedVolume,
}

/// The service's lock behind a guest `FileLock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DevLock {
    pub vol: usize,
    pub handle: u32,
}

/// Device-volume state of one runtime; part of [`DosState`].
#[derive(Default)]
pub struct DeviceState {
    pub(crate) volumes: Vec<DeviceVolume>,
    /// Guest `FileLock` address -> the service's lock.
    pub(crate) locks: HashMap<u32, DevLock>,
    /// The current directory, when it is on a device volume. The handle is
    /// the runtime's own copy, so the guest unlocking the lock it passed to
    /// `CurrentDir` does not pull it out from under the process.
    pub(crate) cwd: Option<DevLock>,
    /// `PROGDIR:`, when the running program is on a device volume: the
    /// runtime's own lock on its directory.
    pub(crate) progdir: Option<DevLock>,
}

/// The one-call memory a packet is built in; see the module docs.
struct Scratch(Vec<u8>);

/// Where in a [`Scratch`] each thing lives. All 4-aligned, because a BPTR is
/// an address over 4.
const NAME_AT: u32 = 0;
/// A second string: the new name of a `Rename`, the comment of a `SetComment`.
const NAME2_AT: u32 = 0x100;
const NAME_MAX: usize = 255;
const FIB_AT: u32 = 0x200;
const FIB_LEN: u32 = 260;
const INFO_AT: u32 = 0x308;
const INFO_LEN: u32 = 36;
const DATE_AT: u32 = 0x330;
const DATA_AT: u32 = 0x340;
/// The most one packet moves: a larger `Read` or `Write` is several of
/// them, so the [`Scratch`] for one stays a bounded size. Small under test,
/// so that a file the test volume has room for takes several.
const MAX_TRANSFER: usize = if cfg!(test) { 4096 } else { 1 << 20 };
/// The most entries one directory listing takes.
const MAX_DIR_ENTRIES: usize = 1 << 20;

/// The host path of a device lock. A device volume's objects have no host
/// path, and code that takes a lock's and goes to the host with it must
/// fail, not find something: an empty path would do that only until a name
/// was joined to it, which makes a path relative to the host process's own
/// directory. A NUL is in no host path, and every host filesystem call
/// refuses a path with one in it, whatever is joined to it.
fn device_lock_host_path() -> std::path::PathBuf {
    std::path::PathBuf::from("\0volamos-device-volume")
}

/// Whether two Latin-1 names are the same ignoring case, as AmigaDOS compares
/// them: the international rules fold the accented letters too (`0xC0..=0xDE`
/// but `0xD7`, to the letter 32 above it).
fn latin1_eq_ignore_case(a: &[u8], b: &[u8]) -> bool {
    fn fold(c: u8) -> u8 {
        match c {
            b'A'..=b'Z' => c + 32,
            0xC0..=0xDE if c != 0xD7 => c + 32,
            _ => c,
        }
    }
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| fold(x) == fold(y))
}

/// The result of a packet that answers `DOSTRUE` or fails with `res2`.
fn done((res1, res2): (u32, u32)) -> Result<(), i32> {
    if res1 == DOSTRUE {
        Ok(())
    } else {
        Err(res2 as i32)
    }
}

impl Scratch {
    fn new(data_len: usize) -> Self {
        Self(vec![0; DATA_AT as usize + data_len])
    }

    fn put_name(&mut self, name: &[u8]) -> Result<u32, i32> {
        self.put_bstr(NAME_AT, name)
    }

    fn put_name2(&mut self, name: &[u8]) -> Result<u32, i32> {
        self.put_bstr(NAME2_AT, name)
    }

    /// A BSTR at `at`, as the BPTR that names it.
    fn put_bstr(&mut self, at: u32, text: &[u8]) -> Result<u32, i32> {
        if text.len() > NAME_MAX {
            return Err(ERROR_LINE_TOO_LONG);
        }
        self.0[at as usize] = text.len() as u8;
        self.0[at as usize + 1..at as usize + 1 + text.len()].copy_from_slice(text);
        Ok(at / 4)
    }
}

impl GuestMemory for Scratch {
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

/// A name from the disk as text. Names on an Amiga disk are Latin-1: each
/// byte is the character of that number, which a lossy UTF-8 reading would
/// turn into U+FFFD (and the name could not be looked up again).
pub(crate) fn latin1_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// The Latin-1 letters Unicode also spells as a base letter and a combining
/// mark: the mark, the bases it goes on, and the letters they make. These are
/// all the canonical decompositions in U+00C0..=U+00FF (UnicodeData.txt, field
/// 5; the list is the one Python's `unicodedata.normalize("NFD", ...)` gives
/// for that range). `\u{178}`, the capital of `\u{ff}`, is not in Latin-1.
const LATIN1_COMPOSITIONS: &[(char, &str, &str)] = &[
    (
        '\u{300}',
        "AEIOUaeiou",
        "\u{c0}\u{c8}\u{cc}\u{d2}\u{d9}\u{e0}\u{e8}\u{ec}\u{f2}\u{f9}",
    ),
    (
        '\u{301}',
        "AEIOUYaeiouy",
        "\u{c1}\u{c9}\u{cd}\u{d3}\u{da}\u{dd}\u{e1}\u{e9}\u{ed}\u{f3}\u{fa}\u{fd}",
    ),
    (
        '\u{302}',
        "AEIOUaeiou",
        "\u{c2}\u{ca}\u{ce}\u{d4}\u{db}\u{e2}\u{ea}\u{ee}\u{f4}\u{fb}",
    ),
    ('\u{303}', "ANOano", "\u{c3}\u{d1}\u{d5}\u{e3}\u{f1}\u{f5}"),
    (
        '\u{308}',
        "AEIOUaeiouy",
        "\u{c4}\u{cb}\u{cf}\u{d6}\u{dc}\u{e4}\u{eb}\u{ef}\u{f6}\u{fc}\u{ff}",
    ),
    ('\u{30a}', "Aa", "\u{c5}\u{e5}"),
    ('\u{327}', "Cc", "\u{c7}\u{e7}"),
];

/// The Latin-1 letter `base` and the combining `mark` after it make, if any.
fn latin1_composed(base: char, mark: char) -> Option<char> {
    let (_, bases, composed) = LATIN1_COMPOSITIONS.iter().find(|(m, _, _)| *m == mark)?;
    composed.chars().nth(bases.chars().position(|b| b == base)?)
}

/// `text` with each base letter and combining mark that make a Latin-1 letter
/// as that letter: a macOS host commonly lists its names decomposed, `n` and
/// U+0303 for `\u{f1}`, and a name copied from a host volume reaches a device
/// volume spelled that way (issue #529). A mark joins the one letter before
/// it; anything else is left as it is. Text with no mark in it, which is every
/// name read off a disk, is returned untouched.
pub(crate) fn compose_latin1(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(|c| LATIN1_COMPOSITIONS.iter().any(|(m, _, _)| *m == c)) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    // The last character, while a mark after it could still join it.
    let mut base: Option<char> = None;
    for c in text.chars() {
        if let Some(composed) = base.and_then(|b| latin1_composed(b, c)) {
            out.pop();
            out.push(composed);
            base = None;
        } else {
            out.push(c);
            base = Some(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// A name as the disk spells it, a decomposed letter as its one Latin-1
/// character ([`compose_latin1`]). Text with a character beyond Latin-1 can't
/// be a name on the disk, and is passed as UTF-8 so that the lookup fails
/// cleanly rather than finding the wrong file.
pub(crate) fn latin1_bytes(text: &str) -> Vec<u8> {
    compose_latin1(text)
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect::<Option<Vec<u8>>>()
        .unwrap_or_else(|| text.as_bytes().to_vec())
}

/// One entry of a directory on a device volume, from its `FileInfoBlock`.
#[derive(Debug, Clone)]
pub(crate) struct DevEntry {
    /// The name as text (Latin-1, see [`latin1_string`]).
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
    pub protection: u32,
    /// Days, minutes and ticks since 1-Jan-1978.
    pub date: (u32, u32, u32),
    pub comment: Vec<u8>,
    /// The user id over the group id.
    pub owner: u32,
}

fn fib_u32(s: &Scratch, at: usize) -> u32 {
    let at = FIB_AT as usize + at;
    u32::from_be_bytes(s.0[at..at + 4].try_into().expect("four bytes"))
}

/// A BSTR in the `FileInfoBlock` at `at`, capped at `cap` bytes.
fn fib_bstr(s: &Scratch, at: usize, cap: usize) -> &[u8] {
    let at = FIB_AT as usize + at;
    let len = (s.0[at] as usize).min(cap);
    &s.0[at + 1..at + 1 + len]
}

fn dev_entry_of(s: &Scratch) -> DevEntry {
    DevEntry {
        name: latin1_string(fib_bstr(s, 8, 107)),
        is_dir: fib_entry_type(s) > 0,
        size: fib_u32(s, 124),
        protection: fib_u32(s, 116),
        date: (fib_u32(s, 132), fib_u32(s, 136), fib_u32(s, 140)),
        comment: fib_bstr(s, 144, 79).to_vec(),
        owner: fib_u32(s, 224),
    }
}

/// `fib_DirEntryType` of the `FileInfoBlock` a call left in `s`: above zero
/// for a directory.
fn fib_entry_type(s: &Scratch) -> i32 {
    let at = FIB_AT as usize + 4;
    i32::from_be_bytes(s.0[at..at + 4].try_into().expect("four bytes"))
}

/// Copies the service's `FileInfoBlock` out to the guest, turning the two
/// BSTRs (`fib_FileName` at 8, `fib_Comment` at 144) into C strings.
fn fib_out(mem: &mut dyn AddressSpace, fib_addr: u32, scratch: &Scratch) {
    let mut fib = scratch.0[FIB_AT as usize..(FIB_AT + FIB_LEN) as usize].to_vec();
    for (at, cap) in [(8usize, 108usize), (144, 80)] {
        let len = (fib[at] as usize).min(cap - 1);
        fib.copy_within(at + 1..at + 1 + len, at);
        fib[at + len] = 0;
    }
    for (i, b) in fib.iter().enumerate() {
        mem.write_u8(fib_addr.wrapping_add(i as u32), *b);
    }
}

impl DosState {
    /// Mounts `vol` as `NAME:`. A name already mounted is an error, and so
    /// is the name of a host volume or assign (see the module docs' "Calls
    /// that do not come here"). The host names are those of the `Vfs` set
    /// when this is called, so volumes are mounted after it is.
    pub fn mount_device_volume(&mut self, name: &str, vol: SharedVolume) -> Result<(), String> {
        if self
            .dev
            .volumes
            .iter()
            .any(|v| v.name.eq_ignore_ascii_case(name))
        {
            return Err(format!("{name}: is already mounted"));
        }
        if self.vfs.as_ref().is_some_and(|vfs| vfs.claims_name(name)) {
            return Err(format!(
                "{name}: is already a volume or assign; mount the disk under another name"
            ));
        }
        vol.borrow_mut().set_mount_name(name);
        self.dev.volumes.push(DeviceVolume {
            name: name.to_string(),
            vol,
        });
        self.dev_sync_vfs();
        Ok(())
    }

    /// Tells the `Vfs` which names are device volumes and whether the
    /// current directory is on one; see the module docs' "Calls that do
    /// not come here". Called whenever either changes, and when the `Vfs`
    /// itself is replaced.
    pub(crate) fn dev_sync_vfs(&mut self) {
        let mut names: Vec<String> = self.dev.volumes.iter().map(|v| v.name.clone()).collect();
        // The labels the disks carry are names too (see `dev_volume_named`),
        // unless the host has the name.
        if let Some(vfs) = self.vfs.as_ref() {
            for v in &self.dev.volumes {
                let Ok(mut vol) = v.vol.try_borrow_mut() else {
                    continue;
                };
                let label = latin1_string(&vol.name());
                if !label.is_empty()
                    && !names.iter().any(|n| n.eq_ignore_ascii_case(&label))
                    && !vfs.claims_name(&label)
                {
                    names.push(label);
                }
            }
        }
        let cwd_on_device = self.dev.cwd.is_some();
        if let Some(vfs) = self.vfs.as_mut() {
            vfs.set_device_volumes(names, cwd_on_device);
        }
    }

    /// Sets or clears the device current directory. The lock it replaces
    /// is the caller's to free.
    pub(crate) fn dev_set_cwd(&mut self, cwd: Option<DevLock>) -> Option<DevLock> {
        let old = std::mem::replace(&mut self.dev.cwd, cwd);
        self.dev_sync_vfs();
        old
    }

    /// The volumes mounted, for a nested runtime to be given the same ones.
    pub fn device_volumes(&self) -> Vec<DeviceVolume> {
        self.dev.volumes.clone()
    }

    fn dev_call(
        &self,
        vol: usize,
        action: u32,
        args: [u32; 7],
        scratch: &mut Scratch,
    ) -> (u32, u32) {
        let v = self.dev.volumes[vol].vol.clone();
        v.borrow_mut().execute(action, args, scratch)
    }

    /// The device volume a volume name (no colon) reaches: the name it was
    /// mounted under, or failing that the label the disk carries (what
    /// `Relabel` changes), as `DH0:` and `Work:` both name a hard disk on an
    /// Amiga. A host volume or an assign of that name comes first, so a disk
    /// can't take a name the user has given something else.
    fn dev_volume_named(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        if let Some(idx) = self
            .dev
            .volumes
            .iter()
            .position(|v| v.name.eq_ignore_ascii_case(name))
        {
            return Some(idx);
        }
        if self.vfs.as_ref().is_some_and(|vfs| vfs.claims_name(name)) {
            return None;
        }
        let wanted = latin1_bytes(name);
        self.dev.volumes.iter().position(|v| {
            v.vol
                .try_borrow_mut()
                .is_ok_and(|mut vol| latin1_eq_ignore_case(&vol.name(), &wanted))
        })
    }

    /// Which device volume `name` is on, the service lock it is relative to
    /// (`0`, the root, for a `NAME:` name) and the part the service reads.
    fn dev_target(&self, name: &str) -> Option<(usize, u32, String)> {
        if let Some((vol, rest)) = name.split_once(':') {
            // `PROGDIR:` is the directory of a program run from a volume
            // held in a disk image.
            if vol.eq_ignore_ascii_case("PROGDIR")
                && let Some(dir) = self.dev.progdir
            {
                return Some((dir.vol, dir.handle, rest.to_string()));
            }
            // `:name` is the root of the current volume.
            if vol.is_empty() {
                let cwd = self.dev.cwd?;
                return Some((cwd.vol, 0, rest.to_string()));
            }
            let Some(idx) = self.dev_volume_named(vol) else {
                // An assign onto a volume held in a disk image (`C:` for
                // `DH0:C`) goes where its target does.
                let through = self.dev_through_assign(vol, rest)?;
                return self.dev_target(&through);
            };
            return Some((idx, 0, rest.to_string()));
        }
        let cwd = self.dev.cwd?;
        Some((cwd.vol, cwd.handle, name.to_string()))
    }

    /// `name:rest` where `name` is an assign (not a host volume) whose first
    /// target leads, through any further assigns, onto a volume held in a
    /// disk image: the same path spelled on that volume (`C:foo` with `C:`
    /// assigned to `DH0:C` is `DH0:C/foo`). `None` otherwise, which is every
    /// assign onto a host directory. Only an assign with a single target is
    /// followed: a multi-assign is left to the host search, as before.
    fn dev_through_assign(&self, name: &str, rest: &str) -> Option<String> {
        const MAX_DEPTH: usize = 8;
        if self.dev.volumes.is_empty() {
            return None;
        }
        let vfs = self.vfs.as_ref()?;
        let (mut name, mut rest) = (name.to_string(), rest.to_string());
        for _ in 0..MAX_DEPTH {
            if vfs.find_volume(&name).is_some() {
                return None;
            }
            // A multi-assign searches several directories in order, and one
            // that has a directory on a disk image as well as host ones is
            // left to the host search: only an assign with a single target
            // is followed onto a volume.
            if vfs.assign_target_count(&name)? != 1 {
                return None;
            }
            let target = vfs.assign_target(&name)?;
            let joined = if rest.is_empty() || target.ends_with([':', '/']) {
                format!("{target}{rest}")
            } else {
                format!("{target}/{rest}")
            };
            let (next, next_rest) = joined.split_once(':')?;
            if self.dev_volume_named(next).is_some() {
                return Some(joined);
            }
            (name, rest) = (next.to_string(), next_rest.to_string());
        }
        None
    }

    /// `name` spelled as a path on the device volume it is on (`DH0:sub/x`),
    /// through an assign or relative to the current directory; `None` if it
    /// is not on one.
    pub(crate) fn dev_canonical_name(&self, name: &str) -> Option<String> {
        let (vol, base, rest) = self.dev_target(name)?;
        let dir = if base == 0 {
            format!("{}:", self.dev.volumes[vol].name)
        } else {
            self.dev_amiga_path(vol, base)
        };
        let sep = if dir.ends_with([':', '/']) || rest.is_empty() {
            ""
        } else {
            "/"
        };
        // The disk's spelling, as `dev_amiga_path` gives for a lock on it.
        Some(format!("{dir}{sep}{}", compose_latin1(&rest)))
    }

    fn dev_amiga_path(&self, vol: usize, handle: u32) -> String {
        let v = self.dev.volumes[vol].vol.clone();
        let rel = v.borrow_mut().lock_path(handle).unwrap_or_default();
        format!("{}:{}", self.dev.volumes[vol].name, latin1_string(&rel))
    }

    /// Makes the guest `FileLock` for service lock `handle`.
    fn dev_new_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        vol: usize,
        handle: u32,
        access: i32,
    ) -> Result<u32, i32> {
        let path = self.dev_amiga_path(vol, handle);
        match self.new_lock(heap, mem, device_lock_host_path(), path, access) {
            Ok(bptr) => {
                self.dev
                    .locks
                    .insert(addr_from_bptr(bptr), DevLock { vol, handle });
                Ok(bptr)
            }
            Err(code) => {
                let mut s = Scratch::new(0);
                self.dev_call(vol, action::FREE_LOCK, [handle, 0, 0, 0, 0, 0, 0], &mut s);
                Err(code)
            }
        }
    }

    /// `Lock(name)` on a device volume; `None` if `name` is not on one.
    pub(crate) fn dev_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        access: i32,
    ) -> Option<Result<u32, i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) = self.dev_call(
            vol,
            action::LOCATE_OBJECT,
            [base, bptr, access as u32, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        Some(self.dev_new_lock(heap, mem, vol, res1, access))
    }

    /// `UnLock`; whether `addr` was a device lock (and is now freed).
    pub(crate) fn dev_unlock(&mut self, heap: &mut GuestHeap, addr: u32) -> bool {
        let Some(lock) = self.dev.locks.remove(&addr) else {
            return false;
        };
        let mut s = Scratch::new(0);
        self.dev_call(
            lock.vol,
            action::FREE_LOCK,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        self.exnext.remove(&addr);
        if let Some(entry) = self.locks.remove(&addr) {
            let _ = heap.free(addr);
            self.released_lock_paths.insert(addr, entry.amiga_path);
        }
        true
    }

    /// `DupLock`; `None` if `addr` is not a device lock.
    pub(crate) fn dev_dup_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Option<Result<u32, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::COPY_DIR,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        Some(self.dev_new_lock(heap, mem, lock.vol, res1, SHARED_LOCK))
    }

    /// `ParentDir`; `None` if `addr` is not a device lock (`0` is the
    /// current directory, which is one when [`DeviceState::cwd`] is set).
    pub(crate) fn dev_parent_dir(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Option<Result<u32, i32>> {
        let lock = if addr == 0 {
            self.dev.cwd?
        } else {
            *self.dev.locks.get(&addr)?
        };
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::PARENT,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        if res1 == 0 {
            // A volume root has no parent: not an error.
            return Some(Ok(0));
        }
        Some(self.dev_new_lock(heap, mem, lock.vol, res1, SHARED_LOCK))
    }

    /// `Examine` or `ExNext`; `None` if `addr` is not a device lock.
    pub(crate) fn dev_examine(
        &mut self,
        mem: &mut dyn AddressSpace,
        addr: u32,
        fib_addr: u32,
        next: bool,
    ) -> Option<Result<(), i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        // ExNext's place in the directory is fib_DiskKey, which the guest
        // carries between calls; Examine starts it again.
        if next {
            for i in 0..4 {
                s.0[FIB_AT as usize + i] = mem.read_u8(fib_addr.wrapping_add(i as u32));
            }
        }
        let which = if next {
            action::EXAMINE_NEXT
        } else {
            action::EXAMINE_OBJECT
        };
        let (res1, res2) = self.dev_call(
            lock.vol,
            which,
            [lock.handle, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res1 == DOSFALSE {
            return Some(Err(match res2 {
                err::NO_MORE_ENTRIES => ERROR_NO_MORE_ENTRIES,
                other => other as i32,
            }));
        }
        fib_out(mem, fib_addr, &s);
        Some(Ok(()))
    }

    /// `CurrentDir` onto a device lock; `None` if `addr` is not one. Leaving
    /// a device directory for a host one is [`Self::dev_leave_cwd`].
    pub(crate) fn dev_current_dir(&mut self, addr: u32) -> Option<Result<u32, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let (copy, res2) = self.dev_call(
            lock.vol,
            action::COPY_DIR,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        self.dev_leave_cwd();
        self.dev_set_cwd(Some(DevLock {
            vol: lock.vol,
            handle: copy,
        }));
        let old = self.current_dir_lock.map(crate::guestmem::bptr_from_addr);
        self.current_dir_lock = Some(addr);
        Some(Ok(old.unwrap_or(0)))
    }

    /// A new service lock on the object the guest lock `addr` is on, for a
    /// process to hold as its own; `None` if `addr` isn't a device lock.
    pub(crate) fn dev_copy_lock_of(&self, addr: u32) -> Option<DevLock> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let (copy, res2) = self.dev_call(
            lock.vol,
            action::COPY_DIR,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        (res2 == 0).then_some(DevLock {
            vol: lock.vol,
            handle: copy,
        })
    }

    /// The running process's device current directory and `PROGDIR:`, taken
    /// out of the runtime for [`crate::dosproc`] to park (they belong to one
    /// process, as the host ones do).
    pub(crate) fn dev_take_process_dirs(&mut self) -> (Option<DevLock>, Option<DevLock>) {
        (self.dev.cwd.take(), self.dev.progdir.take())
    }

    /// Makes `cwd` and `progdir` the running process's device directories.
    pub(crate) fn dev_load_process_dirs(&mut self, cwd: Option<DevLock>, progdir: Option<DevLock>) {
        self.dev.cwd = cwd;
        self.dev.progdir = progdir;
    }

    /// Makes the current directory a copy of the device lock `lock_addr`, as
    /// `CurrentDir` does; whether it is one.
    #[cfg(test)]
    pub(crate) fn dev_adopt_cwd_of(&mut self, lock_addr: u32) -> bool {
        let Some(copy) = self.dev_copy_lock_of(lock_addr) else {
            return false;
        };
        self.dev_leave_cwd();
        self.dev.cwd = Some(copy);
        true
    }

    /// `PROGDIR:` no longer on a device volume.
    pub(crate) fn dev_clear_progdir(&mut self) {
        if let Some(old) = self.dev.progdir.take() {
            self.dev_release_lock(old);
        }
    }

    /// Makes `PROGDIR:` a copy of the device lock `lock_addr`; whether it is
    /// one.
    pub(crate) fn dev_set_progdir(&mut self, lock_addr: u32) -> bool {
        let Some(lock) = self.dev.locks.get(&lock_addr).copied() else {
            return false;
        };
        let mut s = Scratch::new(0);
        let (copy, res2) = self.dev_call(
            lock.vol,
            action::COPY_DIR,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return false;
        }
        if let Some(old) = self.dev.progdir.replace(DevLock {
            vol: lock.vol,
            handle: copy,
        }) {
            self.dev_release_lock(old);
        }
        true
    }

    /// Drops the device current directory, if there is one.
    pub(crate) fn dev_leave_cwd(&mut self) {
        if let Some(cwd) = self.dev_set_cwd(None) {
            self.dev_release_lock(cwd);
        }
    }

    /// Frees a lock the runtime itself holds on the filesystem service.
    pub(crate) fn dev_release_lock(&self, lock: DevLock) {
        let mut s = Scratch::new(0);
        self.dev_call(
            lock.vol,
            action::FREE_LOCK,
            [lock.handle, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
    }

    /// The device current directory as a volume index and service lock, for
    /// a child runtime to be given a copy of ([`Self::dev_adopt_cwd`]).
    pub(crate) fn dev_cwd(&self) -> Option<(usize, u32)> {
        self.dev.cwd.map(|c| (c.vol, c.handle))
    }

    /// Makes the current directory a copy of the parent runtime's lock, which
    /// a `System()`/`Execute()` child inherits as it would on an Amiga.
    pub(crate) fn dev_adopt_cwd(&mut self, vol: usize, handle: u32) {
        let mut s = Scratch::new(0);
        let (copy, res2) = self.dev_call(vol, action::COPY_DIR, [handle, 0, 0, 0, 0, 0, 0], &mut s);
        if res2 == 0 {
            self.dev_set_cwd(Some(DevLock { vol, handle: copy }));
        }
    }

    /// `SameLock`; `None` unless at least one is a device lock.
    pub(crate) fn dev_same_lock(&self, a: u32, b: u32) -> Option<i32> {
        let (la, lb) = (
            self.dev.locks.get(&a).copied(),
            self.dev.locks.get(&b).copied(),
        );
        if la.is_none() && lb.is_none() {
            return None;
        }
        let (Some(la), Some(lb)) = (la, lb) else {
            return Some(crate::doslock::LOCK_DIFFERENT);
        };
        if la.vol != lb.vol {
            return Some(crate::doslock::LOCK_DIFFERENT);
        }
        let mut s = Scratch::new(0);
        let (same, _) = self.dev_call(
            la.vol,
            action::SAME_LOCK,
            [la.handle, lb.handle, 0, 0, 0, 0, 0],
            &mut s,
        );
        Some(if same == DOSTRUE {
            crate::doslock::LOCK_SAME
        } else {
            crate::doslock::LOCK_SAME_VOLUME
        })
    }

    /// `Open(name, mode)` on a device volume; `None` if `name` is not on one.
    pub(crate) fn dev_open(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        access_mode: i32,
    ) -> Option<Result<u32, i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let which = match access_mode {
            MODE_OLDFILE => action::FINDINPUT,
            MODE_NEWFILE => action::FINDOUTPUT,
            MODE_READWRITE => action::FINDUPDATE,
            _ => return Some(Err(crate::dosfile::ERROR_ACTION_NOT_KNOWN)),
        };
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) = self.dev_call(vol, which, [0, base, bptr, 0, 0, 0, 0], &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        let handle = res2;
        let addr = match self.alloc_file_handle(heap, mem, false) {
            Ok(a) => a,
            Err(code) => {
                self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
                return Some(Err(code));
            }
        };
        let path = {
            let dir = self.dev_amiga_path(vol, base);
            let sep = if dir.ends_with(':') || dir.ends_with('/') || rest.is_empty() {
                ""
            } else {
                "/"
            };
            format!("{dir}{sep}{rest}")
        };
        self.handles
            .insert(addr, HostHandle::Device { vol, handle, path });
        Some(Ok(crate::guestmem::bptr_from_addr(addr)))
    }

    /// `Close` of a device file; whether `addr` was one.
    pub(crate) fn dev_close(&mut self, heap: &mut GuestHeap, addr: u32) -> bool {
        if !matches!(self.handles.get(&addr), Some(HostHandle::Device { .. })) {
            return false;
        }
        let Some(HostHandle::Device { vol, handle, .. }) = self.handles.remove(&addr) else {
            return false;
        };
        let mut s = Scratch::new(0);
        self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
        // A handle the guest got from AllocDosObject(DOS_FILEHANDLE) is freed
        // by its own FreeDosObject, not by the ACTION_END that closes it.
        if !self.dos_object_filehandles.contains(&addr) {
            let _ = heap.free(crate::dosfile::file_handle_block(addr));
        }
        true
    }

    fn dev_file(&self, addr: u32) -> Option<(usize, u32)> {
        match self.handles.get(&addr) {
            Some(HostHandle::Device { vol, handle, .. }) => Some((*vol, *handle)),
            _ => None,
        }
    }

    /// `Read` of a device file; `None` if `addr` is not one.
    pub(crate) fn dev_read(&mut self, addr: u32, len: usize) -> Option<Result<Vec<u8>, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        Some(self.dev_read_handle(vol, handle, len))
    }

    /// Reads up to `len` bytes of the service's file `handle`. A filesystem
    /// returns fewer than it was asked for only at the end of the file, and
    /// programs that read a whole file in one `Read` rely on that, so a
    /// request larger than one packet moves is as many packets as it takes.
    fn dev_read_handle(&self, vol: usize, handle: u32, len: usize) -> Result<Vec<u8>, i32> {
        let mut out = Vec::new();
        while out.len() < len {
            let want = (len - out.len()).min(MAX_TRANSFER);
            let mut s = Scratch::new(want);
            let (n, res2) = self.dev_call(
                vol,
                action::READ,
                [handle, DATA_AT, want as u32, 0, 0, 0, 0],
                &mut s,
            );
            if n == crate::ffsvol::READ_WRITE_ERROR {
                return Err(res2 as i32);
            }
            let n = (n as usize).min(want);
            out.extend_from_slice(&s.0[DATA_AT as usize..DATA_AT as usize + n]);
            if n < want {
                break;
            }
        }
        Ok(out)
    }

    /// `Write` to a device file; `None` if `addr` is not one.
    pub(crate) fn dev_write(&mut self, addr: u32, data: &[u8]) -> Option<Result<usize, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        let mut done = 0;
        for chunk in data.chunks(MAX_TRANSFER) {
            let mut s = Scratch::new(chunk.len());
            s.0[DATA_AT as usize..].copy_from_slice(chunk);
            let (n, res2) = self.dev_call(
                vol,
                action::WRITE,
                [handle, DATA_AT, chunk.len() as u32, 0, 0, 0, 0],
                &mut s,
            );
            if n == crate::ffsvol::READ_WRITE_ERROR {
                return Some(Err(res2 as i32));
            }
            done += n as usize;
            if (n as usize) < chunk.len() {
                break;
            }
        }
        Some(Ok(done))
    }

    /// `SetFileSize` of a device file; `None` if `addr` is not one.
    pub(crate) fn dev_set_file_size(
        &mut self,
        addr: u32,
        offset: i32,
        offset_mode: i32,
    ) -> Option<Result<i32, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        let mut s = Scratch::new(0);
        let (size, res2) = self.dev_call(
            vol,
            action::SET_FILE_SIZE,
            [handle, offset as u32, offset_mode as u32, 0, 0, 0, 0],
            &mut s,
        );
        if size == crate::ffsvol::READ_WRITE_ERROR {
            return Some(Err(res2 as i32));
        }
        Some(Ok(size as i32))
    }

    /// `Seek` of a device file; `None` if `addr` is not one. Returns the old
    /// position.
    pub(crate) fn dev_seek(
        &mut self,
        addr: u32,
        position: i32,
        offset_mode: i32,
    ) -> Option<Result<i32, i32>> {
        let (vol, handle) = self.dev_file(addr)?;
        let mut s = Scratch::new(0);
        let (old, res2) = self.dev_call(
            vol,
            action::SEEK,
            [handle, position as u32, offset_mode as u32, 0, 0, 0, 0],
            &mut s,
        );
        if old == crate::ffsvol::READ_WRITE_ERROR {
            return Some(Err(res2 as i32));
        }
        Some(Ok(old as i32))
    }

    /// `CreateDir(name)`; `None` if `name` is not on a device volume. Locks
    /// the new directory exclusively.
    pub(crate) fn dev_create_dir(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
    ) -> Option<Result<u32, i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) =
            self.dev_call(vol, action::CREATE_DIR, [base, bptr, 0, 0, 0, 0, 0], &mut s);
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        Some(self.dev_new_lock(heap, mem, vol, res1, crate::doslock::EXCLUSIVE_LOCK))
    }

    /// `DeleteFile(name)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_delete(&self, name: &str) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        Some(s.put_name(&latin1_bytes(&rest)).and_then(|bptr| {
            done(self.dev_call(
                vol,
                action::DELETE_OBJECT,
                [base, bptr, 0, 0, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `Rename(old, new)`; `None` if neither name is on a device volume. A
    /// rename from one volume to another is `ERROR_RENAME_ACROSS_DEVICES`.
    pub(crate) fn dev_rename(&self, old: &str, new: &str) -> Option<Result<(), i32>> {
        const ERROR_RENAME_ACROSS_DEVICES: i32 = 215;
        let (vol, base, rest, base2, rest2) = match (self.dev_target(old), self.dev_target(new)) {
            (None, None) => return None,
            (Some((vol, base, rest)), Some((vol2, base2, rest2))) if vol == vol2 => {
                (vol, base, rest, base2, rest2)
            }
            // Two device volumes, or one end on one and the other not.
            _ => return Some(Err(ERROR_RENAME_ACROSS_DEVICES)),
        };
        let mut s = Scratch::new(0);
        let names = s
            .put_name(&latin1_bytes(&rest))
            .and_then(|a| Ok((a, s.put_name2(&latin1_bytes(&rest2))?)));
        Some(names.and_then(|(from_name, to_name)| {
            done(self.dev_call(
                vol,
                action::RENAME_OBJECT,
                [base, from_name, base2, to_name, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `MakeLink(name, lock, FALSE)`: a hard link to the object `dest` locks.
    /// `None` if neither is on a device volume. Both have to be on the one
    /// volume, since a link is a pointer into it; a lock on another volume,
    /// or on the host, is a wrong-type object.
    pub(crate) fn dev_make_link_hard(
        &self,
        name: &str,
        dest_lock_addr: u32,
    ) -> Option<Result<(), i32>> {
        const ERROR_OBJECT_WRONG_TYPE: i32 = 212;
        let dest = self.dev.locks.get(&dest_lock_addr).copied();
        let (vol, base, rest) = match (self.dev_target(name), dest) {
            (None, None) => return None,
            (Some((vol, base, rest)), Some(d)) if d.vol == vol => (vol, base, rest),
            _ => return Some(Err(ERROR_OBJECT_WRONG_TYPE)),
        };
        let dest = dest.expect("matched above");
        let mut s = Scratch::new(0);
        Some(s.put_name(&latin1_bytes(&rest)).and_then(|bptr| {
            done(self.dev_call(
                vol,
                action::MAKE_LINK,
                [base, bptr, dest.handle, 0, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `MakeLink(name, path, TRUE)`: a soft link holding `target` as it is
    /// written; `None` if `name` is not on a device volume.
    pub(crate) fn dev_make_link_soft(&self, name: &str, target: &str) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let target = latin1_bytes(target);
        let mut s = Scratch::new(target.len() + 1);
        s.0[DATA_AT as usize..DATA_AT as usize + target.len()].copy_from_slice(&target);
        Some(s.put_name(&latin1_bytes(&rest)).and_then(|bptr| {
            done(self.dev_call(
                vol,
                action::MAKE_LINK,
                [base, bptr, DATA_AT, 1, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `ReadLink`: the path the soft link `path` (from the directory
    /// `lock_addr`) holds; `None` if `lock_addr` is not a device lock.
    pub(crate) fn dev_read_link(&self, lock_addr: u32, path: &str) -> Option<Result<Vec<u8>, i32>> {
        const BUFFER: usize = 8192;
        let lock = *self.dev.locks.get(&lock_addr)?;
        let path = latin1_bytes(path);
        if path.len() > NAME_MAX {
            return Some(Err(ERROR_LINE_TOO_LONG));
        }
        let mut s = Scratch::new(BUFFER);
        s.0[NAME_AT as usize..NAME_AT as usize + path.len()].copy_from_slice(&path);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::READ_LINK,
            [lock.handle, NAME_AT, DATA_AT, BUFFER as u32, 0, 0, 0],
            &mut s,
        );
        Some(match res1 {
            0xFFFF_FFFF => Err(res2 as i32),
            0xFFFF_FFFE => Err(ERROR_LINE_TOO_LONG),
            len => Ok(s.0[DATA_AT as usize..DATA_AT as usize + len as usize].to_vec()),
        })
    }

    /// `SetProtection(name, mask)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_protection(&self, name: &str, mask: u32) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        Some(s.put_name(&latin1_bytes(&rest)).and_then(|bptr| {
            done(self.dev_call(
                vol,
                action::SET_PROTECT,
                [0, base, bptr, mask, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `SetOwner(name, owner)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_owner(&self, name: &str, owner: u32) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        Some(s.put_name(&latin1_bytes(&rest)).and_then(|bptr| {
            done(self.dev_call(
                vol,
                action::SET_OWNER,
                [0, base, bptr, owner, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `SetComment(name, comment)`; `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_comment(&self, name: &str, comment: &[u8]) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let names = s
            .put_name(&latin1_bytes(&rest))
            .and_then(|a| Ok((a, s.put_name2(comment)?)));
        Some(names.and_then(|(name_bptr, comment_bptr)| {
            done(self.dev_call(
                vol,
                action::SET_COMMENT,
                [0, base, name_bptr, comment_bptr, 0, 0, 0],
                &mut s,
            ))
        }))
    }

    /// `SetFileDate(name, date)`, with the `struct DateStamp` at `date_ptr`;
    /// `None` if `name` is not on a device volume.
    pub(crate) fn dev_set_date(
        &self,
        mem: &dyn AddressSpace,
        name: &str,
        date_ptr: u32,
    ) -> Option<Result<(), i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        for i in 0..12 {
            s.0[DATE_AT as usize + i as usize] = mem.read_u8(date_ptr.wrapping_add(i));
        }
        Some(done(self.dev_call(
            vol,
            action::SET_DATE,
            [0, base, bptr, DATE_AT, 0, 0, 0],
            &mut s,
        )))
    }

    /// Whether `name` is on a volume held in a disk image: names one, or has
    /// no volume part while the current directory is on one.
    pub(crate) fn names_device_volume(&self, name: &str) -> bool {
        self.dev_target(name).is_some()
    }

    /// The index of the device volume `name` (`DH0:`) names, for the calls
    /// that act on a whole volume. Anything after the colon is ignored: they
    /// act on the device a path is on, as a handler found by `DeviceProc`
    /// does. A name with no colon names no device here.
    fn dev_volume_index(&self, name: &str) -> Option<usize> {
        let (volume, _) = name.split_once(':')?;
        self.dev_volume_named(volume)
    }

    /// A whole-volume packet action: `Ok(())` or the `IoErr()` code.
    fn dev_volume_action(
        &self,
        vol: usize,
        action: u32,
        args: [u32; 7],
        s: &mut Scratch,
    ) -> Result<(), i32> {
        let (res1, res2) = self.dev_call(vol, action, args, s);
        if res1 == DOSTRUE {
            Ok(())
        } else {
            Err(res2 as i32)
        }
    }

    /// `Inhibit(name, on)`; `None` if `name` isn't a device volume's
    /// (`DH0:`). While inhibited the volume answers every call but another
    /// `Inhibit`, `Format` and `Info` with `ERROR_NOT_A_DOS_DISK`.
    pub(crate) fn dev_inhibit(&self, name: &str, on: bool) -> Option<Result<(), i32>> {
        let vol = self.dev_volume_index(name)?;
        let mut s = Scratch::new(0);
        Some(self.dev_volume_action(
            vol,
            action::INHIBIT,
            [u32::from(on), 0, 0, 0, 0, 0, 0],
            &mut s,
        ))
    }

    /// `Format(name, label, dostype)`: an empty filesystem of `dostype`
    /// with the volume name `label`; `None` if `name` isn't a device
    /// volume's. The volume has to be inhibited, as the autodoc says.
    pub(crate) fn dev_format(
        &self,
        name: &str,
        label: &str,
        dostype: u32,
    ) -> Option<Result<(), i32>> {
        let vol = self.dev_volume_index(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(label)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        Some(self.dev_volume_action(vol, action::FORMAT, [bptr, dostype, 0, 0, 0, 0, 0], &mut s))
    }

    /// `Relabel(name, new)`: the volume's name; `None` if `name` isn't a
    /// device volume's.
    pub(crate) fn dev_relabel(&self, name: &str, new: &str) -> Option<Result<(), i32>> {
        let vol = self.dev_volume_index(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(new)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        Some(self.dev_volume_action(vol, action::RENAME_DISK, [bptr, 0, 0, 0, 0, 0, 0], &mut s))
    }

    /// Whether `addr` is a lock on a device volume.
    pub(crate) fn is_device_lock(&self, addr: u32) -> bool {
        self.dev.locks.contains_key(&addr)
    }

    /// The Amiga path an open device file was opened by; `None` if `fh_addr`
    /// is not one.
    fn dev_fh_path(&self, fh_addr: u32) -> Option<String> {
        match self.handles.get(&fh_addr) {
            Some(HostHandle::Device { path, .. }) => Some(path.clone()),
            _ => None,
        }
    }

    /// `DupLockFromFH`; `None` if `fh_addr` is not a device file. `0` on
    /// failure, as the call answers.
    pub(crate) fn dev_dup_lock_from_fh(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
    ) -> Option<u32> {
        let path = self.dev_fh_path(fh_addr)?;
        Some(
            self.dev_lock(heap, mem, &path, SHARED_LOCK)
                .and_then(Result::ok)
                .unwrap_or(0),
        )
    }

    /// `ParentOfFH`; `None` if `fh_addr` is not a device file. `0` for a
    /// file with no parent to name, or on failure.
    pub(crate) fn dev_parent_of_fh(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
    ) -> Option<u32> {
        let path = self.dev_fh_path(fh_addr)?;
        let Some((vol, rest)) = path.split_once(':') else {
            return Some(0);
        };
        let mut parts: Vec<&str> = rest.split('/').filter(|c| !c.is_empty()).collect();
        if parts.pop().is_none() {
            return Some(0);
        }
        let parent = format!("{vol}:{}", parts.join("/"));
        Some(
            self.dev_lock(heap, mem, &parent, SHARED_LOCK)
                .and_then(Result::ok)
                .unwrap_or(0),
        )
    }

    /// `ExamineFH`; `None` if `fh_addr` is not a device file. The object is
    /// found by the path the file was opened by.
    pub(crate) fn dev_examine_fh(
        &self,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
        fib_addr: u32,
    ) -> Option<Result<(), i32>> {
        let path = self.dev_fh_path(fh_addr)?;
        let (vol, base, rest) = self.dev_target(&path)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (lock, res2) = self.dev_call(
            vol,
            action::LOCATE_OBJECT,
            [base, bptr, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res2 != 0 {
            return Some(Err(res2 as i32));
        }
        let (res1, res2) = self.dev_call(
            vol,
            action::EXAMINE_OBJECT,
            [lock, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        self.dev_call(vol, action::FREE_LOCK, [lock, 0, 0, 0, 0, 0, 0], &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        fib_out(mem, fib_addr, &s);
        Some(Ok(()))
    }

    /// Whether the device lock `addr` is a directory; `None` if it is not a
    /// device lock.
    pub(crate) fn dev_lock_is_dir(&self, addr: u32) -> Option<Result<bool, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::EXAMINE_OBJECT,
            [lock.handle, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        Some(if res1 == DOSTRUE {
            Ok(fib_entry_type(&s) > 0)
        } else {
            Err(res2 as i32)
        })
    }

    /// The entries of the directory the device lock `addr` is, in the order
    /// the directory holds them; `None` if `addr` is not a device lock.
    pub(crate) fn dev_list_dir(&self, addr: u32) -> Option<Result<Vec<DevEntry>, i32>> {
        let lock = *self.dev.locks.get(&addr)?;
        let mut s = Scratch::new(0);
        let args = [lock.handle, FIB_AT / 4, 0, 0, 0, 0, 0];
        let (res1, res2) = self.dev_call(lock.vol, action::EXAMINE_OBJECT, args, &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        if fib_entry_type(&s) <= 0 {
            return Some(Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE));
        }
        let mut out = Vec::new();
        loop {
            // A directory this large, or one whose hash chain loops, is a
            // damaged disk: fail rather than grow without end.
            if out.len() >= MAX_DIR_ENTRIES {
                return Some(Err(crate::dosfile::ERROR_NO_FREE_STORE));
            }
            // fib_DiskKey, which the service wrote, is where it resumes.
            let (res1, res2) = self.dev_call(lock.vol, action::EXAMINE_NEXT, args, &mut s);
            if res1 != DOSTRUE {
                return Some(if res2 == err::NO_MORE_ENTRIES {
                    Ok(out)
                } else {
                    Err(res2 as i32)
                });
            }
            out.push(dev_entry_of(&s));
        }
    }

    /// Fills the `FileInfoBlock` at `fib_addr` for the entry `entry` of the
    /// directory the device lock `dir_addr` is, or for the lock's own object
    /// when `entry` is `None`, and sets `fib_FileName` to `display_name` (an
    /// `AnchorPath` reports a volume root's name as blank, as a lock
    /// reports it as the volume's). `None` if `dir_addr` is not a device lock.
    pub(crate) fn dev_anchor_fib(
        &self,
        mem: &mut dyn AddressSpace,
        dir_addr: u32,
        entry: Option<&str>,
        fib_addr: u32,
        display_name: &str,
    ) -> Option<Result<(), i32>> {
        let lock = *self.dev.locks.get(&dir_addr)?;
        let mut s = Scratch::new(0);
        let mut target = lock.handle;
        let mut found = None;
        if let Some(entry) = entry {
            let bptr = match s.put_name(&latin1_bytes(entry)) {
                Ok(b) => b,
                Err(code) => return Some(Err(code)),
            };
            let (res1, res2) = self.dev_call(
                lock.vol,
                action::LOCATE_OBJECT,
                [lock.handle, bptr, 0, 0, 0, 0, 0],
                &mut s,
            );
            if res2 != 0 {
                return Some(Err(res2 as i32));
            }
            target = res1;
            found = Some(res1);
        }
        let (res1, res2) = self.dev_call(
            lock.vol,
            action::EXAMINE_OBJECT,
            [target, FIB_AT / 4, 0, 0, 0, 0, 0],
            &mut s,
        );
        if let Some(handle) = found {
            self.dev_call(
                lock.vol,
                action::FREE_LOCK,
                [handle, 0, 0, 0, 0, 0, 0],
                &mut s,
            );
        }
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        fib_out(mem, fib_addr, &s);
        let name = latin1_bytes(display_name);
        let n = name.len().min(107);
        for (i, b) in name[..n].iter().enumerate() {
            mem.write_u8(fib_addr.wrapping_add(8 + i as u32), *b);
        }
        mem.write_u8(fib_addr.wrapping_add(8 + n as u32), 0);
        Some(Ok(()))
    }

    /// The whole of the file `name` names, for `LoadSeg`; `None` if `name` is
    /// not on a device volume.
    pub(crate) fn dev_read_file(&mut self, name: &str) -> Option<Result<Vec<u8>, i32>> {
        let (vol, base, rest) = self.dev_target(name)?;
        let mut s = Scratch::new(0);
        let bptr = match s.put_name(&latin1_bytes(&rest)) {
            Ok(b) => b,
            Err(code) => return Some(Err(code)),
        };
        let (res1, res2) =
            self.dev_call(vol, action::FINDINPUT, [0, base, bptr, 0, 0, 0, 0], &mut s);
        if res1 != DOSTRUE {
            return Some(Err(res2 as i32));
        }
        let handle = res2;
        // As much as there is: the read stops at the end of the file.
        let result = self.dev_read_handle(vol, handle, usize::MAX);
        self.dev_call(vol, action::END, [handle, 0, 0, 0, 0, 0, 0], &mut s);
        Some(result)
    }

    /// `Info` for the device volume `lock_addr` is on; `None` if it is not
    /// on one. Fills the guest's 36-byte `InfoData` at `info`, and points
    /// `id_VolumeNode` at the volume's `DosList` node, which real `C:Info`
    /// reads the name through.
    pub(crate) fn dev_info(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        lock_addr: u32,
        info: u32,
    ) -> Option<Result<(), i32>> {
        let vol = match self.dev.locks.get(&lock_addr) {
            Some(lock) => lock.vol,
            // No lock means the current directory's volume.
            None if lock_addr == 0 => self.dev.cwd?.vol,
            None => return None,
        };
        Some(self.dev_info_of(heap, mem, vol, info))
    }

    /// `ACTION_DISK_INFO` for the device volume called `name` (any case), as
    /// `DoPkt` to that volume's `dol_Task` asks for it; `None` if there is
    /// no such volume.
    pub(crate) fn dev_info_named(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        info: u32,
    ) -> Option<Result<(), i32>> {
        let vol = self
            .dev
            .volumes
            .iter()
            .position(|v| v.name.eq_ignore_ascii_case(name))?;
        Some(self.dev_info_of(heap, mem, vol, info))
    }

    /// The names of the volumes mounted from disk images, for the `DosList`.
    pub(crate) fn device_volume_names(&self) -> Vec<String> {
        self.dev.volumes.iter().map(|v| v.name.clone()).collect()
    }

    fn dev_info_of(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        vol: usize,
        info: u32,
    ) -> Result<(), i32> {
        const ID_VOLUMENODE_OFFSET: u32 = 28;
        let mut s = Scratch::new(0);
        let (res1, res2) = self.dev_call(
            vol,
            action::DISK_INFO,
            [INFO_AT / 4, 0, 0, 0, 0, 0, 0],
            &mut s,
        );
        if res1 != DOSTRUE {
            return Err(res2 as i32);
        }
        for i in 0..INFO_LEN {
            mem.write_u8(info.wrapping_add(i), s.0[(INFO_AT + i) as usize]);
        }
        let name = self.dev.volumes[vol].name.clone();
        let node = crate::dosdevlist::volume_node(heap, mem, self, &name);
        mem.write_u32(
            info.wrapping_add(ID_VOLUMENODE_OFFSET),
            crate::guestmem::bptr_from_addr(node),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diskimage::MemBlockDevice;
    use crate::ffsvol::tests::build_test_volume;
    use crate::guestmem::GuestHeap;
    use crate::memory::FlatMemory;

    fn mounted(writable: bool) -> (DosState, GuestHeap, FlatMemory, SharedVolume) {
        let disk = MemBlockDevice::from_bytes(build_test_volume(), false);
        let vol = FfsVolume::open(Rc::new(RefCell::new(disk)), writable, None).unwrap();
        let vol = Rc::new(RefCell::new(vol));
        let vfs = crate::vfs::Vfs::new(crate::vfs::VfsConfig {
            volumes: vec![("SYS".to_string(), std::env::temp_dir())],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        let mut dos = DosState::new(Some(vfs));
        dos.mount_device_volume("DH0", vol.clone()).unwrap();
        (
            dos,
            GuestHeap::new(0x1000, 0x1_0000),
            FlatMemory::new(0x2_0000),
            vol,
        )
    }

    fn cstr(mem: &FlatMemory, addr: u32) -> String {
        let mut out = Vec::new();
        let mut a = addr;
        while mem.read_u8(a) != 0 {
            out.push(mem.read_u8(a));
            a += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    const FIB: u32 = 0x1_8000;

    #[test]
    fn a_device_volume_is_locked_examined_and_listed_by_name() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let root = dos
            .lock(&mut heap, &mut mem, "dh0:", SHARED_LOCK)
            .expect("the volume root locks, whatever the case of its name");
        let addr = addr_from_bptr(root);
        dos.examine(&mut mem, addr, FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "TestVol", "fib_FileName is a C string");
        let mut names = Vec::new();
        while dos.ex_next(&mut mem, addr, FIB).is_ok() {
            names.push(cstr(&mem, FIB + 8));
        }
        names.sort();
        assert!(names.contains(&"readme.txt".to_string()), "{names:?}");
        assert!(names.contains(&"sub".to_string()), "{names:?}");
        assert_eq!(
            dos.ex_next(&mut mem, addr, FIB),
            Err(ERROR_NO_MORE_ENTRIES),
            "the directory is exhausted"
        );
        dos.unlock(&mut heap, addr);
        assert!(dos.dev.locks.is_empty() && dos.locks.is_empty());
    }

    #[test]
    fn a_missing_object_fails_with_object_not_found() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "DH0:nothing", SHARED_LOCK),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn a_file_on_a_device_volume_is_opened_read_seeked_and_closed() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/nested.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 6).unwrap(), b"nested");
        assert_eq!(dos.seek(fh, 1, 0 /* current */).unwrap(), 6);
        assert_eq!(dos.read(fh, 100).unwrap(), b"content");
        assert_eq!(dos.name_from_fh(fh).unwrap(), "DH0:sub/nested.txt");
        assert!(dos.close(&mut heap, fh));
        assert!(dos.handles.is_empty());
    }

    #[test]
    fn current_dir_on_a_device_volume_makes_relative_names_resolve_there() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let nested = dos.lock(&mut heap, &mut mem, "nested.txt", SHARED_LOCK);
        assert!(nested.is_ok(), "relative to the device current directory");
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(nested.unwrap())).unwrap(),
            "DH0:sub/nested.txt"
        );
        // ParentDir of the current directory (lock 0) is the root.
        let parent = dos.parent_dir(&mut heap, &mut mem, 0).unwrap();
        assert_ne!(parent, 0);
        assert_eq!(dos.name_from_lock(addr_from_bptr(parent)).unwrap(), "DH0:");
        let up = dos
            .parent_dir(&mut heap, &mut mem, addr_from_bptr(parent))
            .unwrap();
        assert_eq!(up, 0, "a volume root has no parent");
        // Leaving it for the start directory goes back to host paths.
        dos.current_dir(0).unwrap();
        assert!(dos.dev.cwd.is_none());
    }

    #[test]
    fn same_lock_tells_one_object_from_another_on_a_device_volume() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let a = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        let b = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        let c = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        let (a, b, c) = (addr_from_bptr(a), addr_from_bptr(b), addr_from_bptr(c));
        assert_eq!(dos.same_lock(a, b), crate::doslock::LOCK_SAME);
        assert_eq!(dos.same_lock(a, c), crate::doslock::LOCK_SAME_VOLUME);
        let dup = dos.dup_lock(&mut heap, &mut mem, a).unwrap();
        assert_eq!(
            dos.same_lock(a, addr_from_bptr(dup)),
            crate::doslock::LOCK_SAME
        );
    }

    #[test]
    fn a_file_written_through_the_dos_layer_reaches_the_disk() {
        let (mut dos, mut heap, mut mem, vol) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:new.txt", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, b"hello disk").unwrap(), 10);
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:new.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 64).unwrap(), b"hello disk");
        assert!(vol.borrow().writable());
    }

    #[test]
    fn reading_exactly_the_length_of_a_file_returns_all_of_it() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:exact.txt", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, b"hello from filetest\n").unwrap(), 20);
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:exact.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 20).unwrap(), b"hello from filetest\n");
    }

    #[test]
    fn a_program_on_a_device_volume_is_loaded_by_loadseg() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let hello =
            std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/hello")).unwrap();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:hello", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, &hello).unwrap(), hello.len());
        assert!(dos.close(&mut heap, fh));
        let seglist = dos
            .load_seg(&mut heap, &mut mem, "DH0:hello")
            .expect("a hunk executable on the volume loads");
        assert_ne!(seglist, 0);
        assert_eq!(
            dos.load_seg(&mut heap, &mut mem, "DH0:readme.txt"),
            Err(crate::dosfile::ERROR_FILE_NOT_OBJECT),
            "a file that is not an executable is refused"
        );
        assert_eq!(
            dos.load_seg(&mut heap, &mut mem, "DH0:nothing"),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    fn examined(dos: &mut DosState, heap: &mut GuestHeap, mem: &mut FlatMemory, name: &str) {
        let lock = dos.lock(heap, mem, name, SHARED_LOCK).unwrap();
        dos.examine(mem, addr_from_bptr(lock), FIB).unwrap();
        dos.unlock(heap, addr_from_bptr(lock));
    }

    #[test]
    fn a_directory_is_created_renamed_and_deleted_by_name() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let lock = dos.create_dir(&mut heap, &mut mem, "DH0:made").unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
            "DH0:made"
        );
        dos.unlock(&mut heap, addr_from_bptr(lock));
        assert_eq!(
            dos.create_dir(&mut heap, &mut mem, "DH0:made"),
            Err(crate::dosfile::ERROR_OBJECT_EXISTS)
        );

        dos.rename("DH0:made", "DH0:sub/moved").unwrap();
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:made", SHARED_LOCK)
                .is_err()
        );
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:sub/moved", SHARED_LOCK)
                .is_ok()
        );

        // `sub` is not empty any more, and `moved` is held by the lock above.
        assert_eq!(dos.delete_file("DH0:sub"), Err(216));
        assert_eq!(dos.delete_file("DH0:sub/moved"), Err(202));
    }

    #[test]
    fn deleting_a_released_file_removes_it() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        dos.delete_file("DH0:readme.txt").unwrap();
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn a_rename_between_a_device_volume_and_a_host_one_is_refused() {
        let (mut dos, _, _, _) = mounted(true);
        assert_eq!(dos.rename("DH0:readme.txt", "SYS:readme.txt"), Err(215));
        assert_eq!(dos.rename("SYS:readme.txt", "DH0:readme.txt"), Err(215));
    }

    #[test]
    fn protection_comment_and_date_are_set_and_read_back_through_examine() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        crate::dosprotect::set_protection(&dos, "DH0:readme.txt", 0x10).unwrap();
        dos.dev_set_comment("DH0:readme.txt", b"a note")
            .unwrap()
            .unwrap();
        // days, minutes, ticks of a DateStamp at 0x1_7000.
        for (i, v) in [9000u32, 600, 100].iter().enumerate() {
            mem.write_u32(0x1_7000 + 4 * i as u32, *v);
        }
        crate::dossetfiledate::set_file_date(&dos, &mem, "DH0:readme.txt", 0x1_7000).unwrap();

        examined(&mut dos, &mut heap, &mut mem, "DH0:readme.txt");
        assert_eq!(mem.read_u32(FIB + 116), 0x10, "fib_Protection");
        assert_eq!(cstr(&mem, FIB + 144), "a note", "fib_Comment is a C string");
        assert_eq!(mem.read_u32(FIB + 132), 9000, "fib_Date days");
        assert_eq!(mem.read_u32(FIB + 136), 600);
        assert_eq!(mem.read_u32(FIB + 140), 100);
    }

    #[test]
    fn the_owner_is_kept_on_the_disk_and_read_back_through_examine() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        dos.dev_set_owner("DH0:readme.txt", 0x0123_4567)
            .unwrap()
            .unwrap();
        examined(&mut dos, &mut heap, &mut mem, "DH0:readme.txt");
        assert_eq!(mem.read_u16(FIB + 224), 0x0123, "fib_OwnerUID");
        assert_eq!(mem.read_u16(FIB + 226), 0x4567, "fib_OwnerGID");
        assert_eq!(
            dos.dev_set_owner("DH0:nothing", 1),
            Some(Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND))
        );
        assert_eq!(dos.dev_set_owner("SYS:readme.txt", 1), None);

        let (dos, _, _, _) = mounted(false);
        assert_eq!(
            dos.dev_set_owner("DH0:readme.txt", 1),
            Some(Err(crate::dosfile::ERROR_DISK_WRITE_PROTECTED))
        );
    }

    #[test]
    fn a_refused_current_dir_leaves_the_device_current_directory_alone() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        // A host lock on a volume that does not exist can't be entered.
        dos.locks.insert(
            0xDEAD0,
            crate::doslock::LockEntry {
                host_path: std::path::PathBuf::new(),
                amiga_path: "NOSUCH:".to_string(),
                access: SHARED_LOCK,
            },
        );
        assert!(dos.current_dir(0xDEAD0).is_err());
        assert!(dos.dev.cwd.is_some(), "the process stayed where it was");
        assert!(
            dos.lock(&mut heap, &mut mem, "nested.txt", SHARED_LOCK)
                .is_ok()
        );
    }

    #[test]
    fn a_bare_colon_is_the_root_of_the_device_volume_the_process_is_on() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let lock = dos
            .lock(&mut heap, &mut mem, ":readme.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
            "DH0:readme.txt"
        );
    }

    #[test]
    fn info_with_no_lock_describes_the_device_volume_the_process_is_on() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert!(dos.dev_info(&mut heap, &mut mem, 0, 0x1_7000).is_none());
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        dos.dev_info(&mut heap, &mut mem, 0, 0x1_7000)
            .expect("the cwd is on a device volume")
            .unwrap();
        assert_eq!(mem.read_u32(0x1_7000 + 12), 2000, "id_NumBlocks");
    }

    #[test]
    fn set_file_size_on_a_device_file_shrinks_it() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_READWRITE)
                .unwrap(),
        );
        assert_eq!(dos.set_file_size(fh, 5, -1).unwrap(), 5);
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 100).unwrap(), b"hello");
    }

    #[test]
    fn opening_an_open_file_for_output_is_refused() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let _held = dos
            .open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
            .unwrap();
        assert_eq!(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_NEWFILE),
            Err(202)
        );
    }

    #[test]
    fn a_child_runtime_starts_in_the_parents_device_directory() {
        let (mut dos, mut heap, mut mem, vol) = mounted(false);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let (vol_index, handle) = dos.dev_cwd().unwrap();

        let mut child = DosState::new(None);
        child.mount_device_volume("DH0", vol).unwrap();
        child.dev_adopt_cwd(vol_index, handle);
        let mut child_heap = GuestHeap::new(0x1000, 0x1_0000);
        let mut child_mem = FlatMemory::new(0x2_0000);
        assert!(
            child
                .lock(&mut child_heap, &mut child_mem, "nested.txt", SHARED_LOCK)
                .is_ok()
        );
    }

    #[test]
    fn an_open_device_file_is_examined_locked_and_followed_to_its_parent() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/nested.txt", MODE_OLDFILE)
                .unwrap(),
        );
        dos.examine_fh(&mut mem, fh, FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "nested.txt");
        assert_eq!(mem.read_u32(FIB + 124), 14, "fib_Size");

        let dup = dos.dup_lock_from_fh(&mut heap, &mut mem, fh);
        assert_ne!(dup, 0);
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(dup)).unwrap(),
            "DH0:sub/nested.txt"
        );
        let parent = dos.parent_of_fh(&mut heap, &mut mem, fh);
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(parent)).unwrap(),
            "DH0:sub"
        );

        // A file in the root has the root for its parent; the root's own
        // handle has none.
        let top = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        let root = dos.parent_of_fh(&mut heap, &mut mem, top);
        assert_eq!(dos.name_from_lock(addr_from_bptr(root)).unwrap(), "DH0:");
    }

    #[test]
    fn a_latin1_name_the_guest_passes_is_found_on_the_volume() {
        use crate::guestmem::guest_name;
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        // The test volume has a file whose name starts with the byte 0xE9.
        let by_bytes = guest_name(b"DH0:\xE9dit.txt");
        assert_eq!(by_bytes, "DH0:\u{e9}dit.txt", "read as Latin-1, not U+FFFD");
        let lock = dos.lock(&mut heap, &mut mem, &by_bytes, SHARED_LOCK);
        assert!(lock.is_ok(), "{lock:?}");
        // The same name as UTF-8 (a UTF-8 aware program) finds it too.
        let utf8 = guest_name("DH0:\u{e9}dit.txt".as_bytes());
        assert!(dos.lock(&mut heap, &mut mem, &utf8, SHARED_LOCK).is_ok());
        // And it can be opened and read by that name.
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, &by_bytes, MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 64).unwrap(), b"accented name");
    }

    #[test]
    fn a_decomposed_name_is_the_latin1_letter_on_the_disk() {
        // The three names of issue #529, as a macOS host lists them.
        assert_eq!(latin1_bytes("espan\u{303}a.country"), b"espa\xF1a.country");
        assert_eq!(
            latin1_bytes("o\u{308}sterreich.country"),
            b"\xF6sterreich.country"
        );
        assert_eq!(
            latin1_bytes("tu\u{308}rkiye.country"),
            b"t\xFCrkiye.country"
        );
        // Precomposed text is unchanged, and so is the capital.
        assert_eq!(latin1_bytes("espa\u{f1}a"), b"espa\xF1a");
        assert_eq!(latin1_bytes("A\u{30a}C\u{327}"), b"\xC5\xC7");
        // Each of the 53 pairs makes a letter of U+00C0..=U+00FF, once.
        let mut made = std::collections::HashSet::new();
        for (mark, bases, composed) in LATIN1_COMPOSITIONS {
            assert_eq!(bases.chars().count(), composed.chars().count());
            for base in bases.chars() {
                let bytes = latin1_bytes(&format!("{base}{mark}"));
                assert!(matches!(bytes[..], [0xC0..=0xFF]), "{base} {mark:?}");
                assert!(made.insert(bytes[0]), "{base} {mark:?}");
            }
        }
        assert_eq!(made.len(), 53);
        // A mark that makes no Latin-1 letter with its base is beyond Latin-1
        // (the whole name goes as UTF-8), and a mark joins one letter only.
        assert_eq!(latin1_bytes("x\u{303}"), "x\u{303}".as_bytes());
        assert_eq!(
            latin1_bytes("e\u{301}\u{301}"),
            "e\u{301}\u{301}".as_bytes()
        );
        assert_eq!(latin1_bytes("\u{301}e"), "\u{301}e".as_bytes());
        assert_eq!(latin1_bytes("\u{178}"), "\u{178}".as_bytes());
    }

    #[test]
    fn a_decomposed_name_finds_and_creates_the_latin1_one_on_the_volume() {
        // The test volume has a file whose name starts with the byte 0xE9.
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let found = dos.lock(&mut heap, &mut mem, "DH0:e\u{301}dit.txt", SHARED_LOCK);
        assert!(found.is_ok(), "{found:?}");
        // The path recorded for it is the disk's spelling, not the caller's.
        assert_eq!(
            dos.dev_canonical_name("DH0:e\u{301}dit.txt").as_deref(),
            Some("DH0:\u{e9}dit.txt")
        );
        // A new file made under a decomposed name is listed precomposed.
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let made = dos.open(
            &mut heap,
            &mut mem,
            "DH0:espan\u{303}a.country",
            MODE_NEWFILE,
        );
        assert!(made.is_ok(), "{made:?}");
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:espa\u{f1}a.country", SHARED_LOCK)
                .is_ok()
        );
    }

    #[test]
    fn progdir_on_a_device_volume_is_the_programs_directory() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert!(
            dos.lock(&mut heap, &mut mem, "PROGDIR:nested.txt", SHARED_LOCK)
                .is_err(),
            "no program directory yet"
        );
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        assert!(dos.dev_set_progdir(addr_from_bptr(sub)));
        let lock = dos
            .lock(&mut heap, &mut mem, "PROGDIR:nested.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
            "DH0:sub/nested.txt"
        );
        // A host lock is not a device directory.
        assert!(!dos.dev_set_progdir(0xBEEF0));
    }

    #[test]
    fn a_device_volume_is_inhibited_formatted_and_uninhibited() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        assert!(
            dos.dev_inhibit("NOPE:", true).is_none(),
            "not a device volume"
        );
        assert!(
            dos.dev_inhibit("DH0", true).is_none(),
            "the colon is part of the name"
        );
        // Anything after the colon is ignored: it acts on the device.
        assert_eq!(dos.dev_inhibit("DH0:sub", false), Some(Ok(())));

        // Format has to be inhibited, as the autodoc says.
        assert_eq!(dos.dev_format("DH0:", "Fresh", 0x444F_5301), Some(Err(202)));

        assert_eq!(dos.dev_inhibit("dh0:", true), Some(Ok(())));
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK),
            Err(225),
            "an inhibited volume is not a DOS disk"
        );
        assert_eq!(
            dos.dev_format("DH0:", "Fresh", 0x4142_4344),
            Some(Err(225)),
            "a type that isn't DOS\\0 to DOS\\7"
        );
        assert_eq!(dos.dev_format("DH0:", "Fresh", 0x444F_5301), Some(Ok(())));
        assert_eq!(dos.dev_inhibit("DH0:", false), Some(Ok(())));

        // The old files are gone, and the volume is called what it was given.
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
                .is_err()
        );
        let root = dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap();
        dos.examine(&mut mem, addr_from_bptr(root), FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "Fresh");
        assert!(
            dos.ex_next(&mut mem, addr_from_bptr(root), FIB).is_err(),
            "empty"
        );
    }

    #[test]
    fn a_lock_from_before_a_format_fails_cleanly_and_can_still_be_released() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let old = addr_from_bptr(
            dos.lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
                .unwrap(),
        );
        assert_eq!(dos.dev_inhibit("DH0:", true), Some(Ok(())));
        assert_eq!(dos.dev_format("DH0:", "Fresh", 0x444F_5301), Some(Ok(())));
        assert_eq!(dos.dev_inhibit("DH0:", false), Some(Ok(())));

        // The lock was on a directory of the old filesystem: it answers with
        // an error, and a new lock is not mistaken for it.
        assert!(dos.examine(&mut mem, old, FIB).is_err());
        let fresh = addr_from_bptr(dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap());
        assert!(dos.examine(&mut mem, fresh, FIB).is_ok());
        assert!(
            dos.examine(&mut mem, old, FIB).is_err(),
            "still the old one"
        );
        dos.unlock(&mut heap, old);
        assert!(dos.dev.locks.contains_key(&fresh) && !dos.dev.locks.contains_key(&old));
    }

    #[test]
    fn relabel_renames_the_volume_and_a_read_only_one_refuses() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        assert_eq!(dos.dev_relabel("DH0:", "Work"), Some(Ok(())));
        let root = dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap();
        dos.examine(&mut mem, addr_from_bptr(root), FIB).unwrap();
        assert_eq!(cstr(&mem, FIB + 8), "Work");
        assert!(dos.dev_relabel("NOPE:", "x").is_none());

        let (dos_ro, ..) = mounted(false);
        assert_eq!(dos_ro.dev_relabel("DH0:", "Work"), Some(Err(214)));
        assert_eq!(dos_ro.dev_inhibit("DH0:", true), Some(Ok(())));
        assert_eq!(dos_ro.dev_format("DH0:", "X", 0x444F_5301), Some(Err(214)));
    }

    #[test]
    fn an_assign_onto_a_device_volume_goes_where_its_target_does() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let vfs = dos.vfs.as_mut().unwrap();
        vfs.set_assign("C", vec!["DH0:sub".to_string()]);
        vfs.set_assign("TOOLS", vec!["c:".to_string()]); // an assign onto an assign
        vfs.set_assign("HOSTCOPY", vec!["SYS:".to_string()]); // an ordinary host assign

        for name in ["C:nested.txt", "c:nested.txt", "TOOLS:nested.txt"] {
            let lock = dos.lock(&mut heap, &mut mem, name, SHARED_LOCK);
            let lock = lock.unwrap_or_else(|e| panic!("{name}: error {e}"));
            assert_eq!(
                dos.name_from_lock(addr_from_bptr(lock)).unwrap(),
                "DH0:sub/nested.txt",
                "{name}"
            );
        }
        assert_eq!(
            dos.dev_canonical_name("C:nested.txt").as_deref(),
            Some("DH0:sub/nested.txt")
        );
        assert_eq!(dos.dev_canonical_name("C:").as_deref(), Some("DH0:sub"));

        // A file is opened through it, and a host assign is left alone.
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "C:nested.txt", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 64).unwrap(), b"nested content");
        // A multi-assign keeps searching the host directories, as before,
        // even when its first target is on the image.
        let vfs = dos.vfs.as_mut().unwrap();
        vfs.set_assign("MULTI", vec!["DH0:sub".to_string(), "SYS:".to_string()]);
        assert!(dos.dev_canonical_name("MULTI:nested.txt").is_none());
        assert!(dos.dev_canonical_name("HOSTCOPY:x").is_none());
        assert!(dos.dev_canonical_name("NOSUCH:x").is_none());
    }

    #[test]
    fn an_assign_loop_or_a_dead_end_is_not_a_device_name() {
        let (dos, ..) = {
            let (mut dos, heap, mem, vol) = mounted(false);
            let vfs = dos.vfs.as_mut().unwrap();
            vfs.set_assign("A", vec!["B:".to_string()]);
            vfs.set_assign("B", vec!["A:".to_string()]);
            vfs.set_assign("GONE", vec!["NOWHERE:".to_string()]);
            (dos, heap, mem, vol)
        };
        assert!(dos.dev_canonical_name("A:x").is_none(), "a loop ends");
        assert!(dos.dev_canonical_name("GONE:x").is_none());
    }

    #[test]
    fn a_read_only_volume_refuses_to_change_anything() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert_eq!(dos.create_dir(&mut heap, &mut mem, "DH0:x"), Err(214));
        assert_eq!(dos.delete_file("DH0:readme.txt"), Err(214));
        assert_eq!(dos.rename("DH0:readme.txt", "DH0:y"), Err(214));
        assert_eq!(
            crate::dosprotect::set_protection(&dos, "DH0:readme.txt", 0),
            Err(214)
        );
    }

    #[test]
    fn a_read_only_volume_refuses_to_create_a_file() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        assert_eq!(
            dos.open(&mut heap, &mut mem, "DH0:new.txt", MODE_NEWFILE),
            Err(214)
        );
    }

    #[test]
    fn a_name_longer_than_a_bstr_is_line_too_long() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let long = format!("DH0:{}", "x".repeat(300));
        assert_eq!(
            dos.lock(&mut heap, &mut mem, &long, SHARED_LOCK),
            Err(ERROR_LINE_TOO_LONG)
        );
    }

    #[test]
    fn mounting_a_name_twice_is_an_error() {
        let (mut dos, _, _, vol) = mounted(false);
        assert!(dos.mount_device_volume("dh0", vol).is_err());
    }

    #[test]
    fn mounting_under_the_name_of_a_host_volume_is_an_error() {
        let (mut dos, _, _, vol) = mounted(false);
        let refused = dos.mount_device_volume("sys", vol).unwrap_err();
        assert!(refused.contains("already a volume or assign"), "{refused}");
    }

    #[test]
    fn a_read_longer_than_one_packet_moves_returns_the_whole_request() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let data: Vec<u8> = (0..MAX_TRANSFER * 2 + 100).map(|i| i as u8).collect();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:long.dat", MODE_NEWFILE)
                .unwrap(),
        );
        assert_eq!(dos.write(fh, &data).unwrap(), data.len());
        assert!(dos.close(&mut heap, fh));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:long.dat", MODE_OLDFILE)
                .unwrap(),
        );
        // Short of the end of the file, a Read returns all it was asked for.
        let most = dos.read(fh, data.len() - 50).unwrap();
        assert_eq!(most, data[..data.len() - 50]);
        // Only the end of the file makes it short.
        assert_eq!(
            dos.read(fh, MAX_TRANSFER * 3).unwrap(),
            data[data.len() - 50..]
        );
        assert!(dos.read(fh, 10).unwrap().is_empty());
    }

    #[test]
    fn a_file_whose_handle_the_volume_dropped_fails_instead_of_reading_as_empty() {
        let (mut dos, mut heap, mut mem, vol) = mounted(true);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_OLDFILE)
                .unwrap(),
        );
        // INHIBIT and back, as a format through the shared volume does.
        let mut s = Scratch::new(0);
        vol.borrow_mut()
            .execute(action::INHIBIT, [1, 0, 0, 0, 0, 0, 0], &mut s);
        vol.borrow_mut().execute(action::INHIBIT, [0; 7], &mut s);
        assert_eq!(
            dos.read(fh, 10),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
        assert_eq!(
            dos.write(fh, b"x"),
            Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn a_read_only_volume_opens_an_existing_file_readwrite_and_fails_the_write() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:readme.txt", MODE_READWRITE)
                .expect("an existing file opens, as on a write-protected floppy"),
        );
        assert_eq!(dos.read(fh, 5).unwrap(), b"hello");
        assert_eq!(dos.write(fh, b"x"), Err(214));
        assert_eq!(
            dos.open(&mut heap, &mut mem, "DH0:absent.txt", MODE_READWRITE),
            Err(214)
        );
    }

    #[test]
    fn a_name_on_a_device_volume_is_never_resolved_as_a_host_path() {
        use crate::vfs::{ResolveMode, VfsError};
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let resolve = |dos: &DosState, name: &str| {
            dos.vfs
                .as_ref()
                .unwrap()
                .resolve(name, ResolveMode::ParentMustExist)
        };
        // By volume name, wherever the process is.
        let refused = resolve(&dos, "dh0:readme.txt").unwrap_err();
        assert!(matches!(refused, VfsError::DeviceVolume { .. }));
        assert_eq!(
            crate::dosfile::map_vfs_error(&refused),
            crate::dosfile::ERROR_ACTION_NOT_KNOWN
        );
        assert!(resolve(&dos, "anything").is_ok(), "the cwd is a host one");

        // And by a relative name or a bare colon, once the current
        // directory is on the volume: the host directory the process left
        // is not where those are.
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        for name in ["anything", "", ":anything", "#?"] {
            assert!(
                matches!(resolve(&dos, name), Err(VfsError::DeviceVolume { .. })),
                "{name:?}"
            );
        }
        assert!(
            resolve(&dos, "SYS:anything").is_ok(),
            "a host volume by name"
        );

        dos.current_dir(0).unwrap();
        assert!(
            resolve(&dos, "anything").is_ok(),
            "back on a host directory"
        );
    }

    #[test]
    fn a_device_lock_has_a_host_path_nothing_on_the_host_can_be_found_by() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let root = dos.lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK).unwrap();
        let host_path = dos.locks[&addr_from_bptr(root)].host_path.clone();
        assert!(std::fs::metadata(&host_path).is_err());
        // Nor by a name joined to it, which from an empty path would be a
        // file in the host process's own directory.
        assert!(std::fs::metadata(host_path.join(".")).is_err());
        assert!(std::fs::read_dir(host_path.join(".")).is_err());
    }

    #[test]
    fn system_is_told_the_device_directory_the_caller_is_in_when_it_calls() {
        let (mut dos, mut heap, mut mem, _) = mounted(false);
        let program = std::env::temp_dir().join(format!("volamos-devcwd-{}", std::process::id()));
        std::fs::write(&program, b"").unwrap();
        let command = format!("SYS:{}", program.file_name().unwrap().to_str().unwrap());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = seen.clone();
        dos.system_runner = Some(Box::new(move |req| {
            record.borrow_mut().push(req.device_cwd);
            0
        }));

        assert_eq!(dos.system(&command, true, &HashMap::new()), 0);
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        assert_eq!(dos.system(&command, true, &HashMap::new()), 0);
        std::fs::remove_file(&program).unwrap();

        let seen = seen.borrow();
        assert_eq!(seen[0], None, "the caller was on a host directory");
        assert_eq!(seen[1], dos.dev_cwd());
        assert!(seen[1].is_some());
    }

    #[test]
    fn a_soft_link_made_with_makelink_is_followed_and_read_back() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        dos.make_link_soft("DH0:sub/via", "nested.txt").unwrap();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/via", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 100).unwrap(), b"nested content");
        dos.close(&mut heap, fh);
        // `ReadLink` gives the path as stored.
        let dir = addr_from_bptr(
            dos.lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
                .unwrap(),
        );
        assert_eq!(dos.read_link(dir, "via").unwrap(), b"nested.txt");
        assert_eq!(
            dos.read_link(dir, "nested.txt"),
            Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE)
        );
        // Deleting it takes the link, not the file.
        dos.delete_file("DH0:sub/via").unwrap();
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:sub/nested.txt", SHARED_LOCK)
                .is_ok()
        );
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:sub/via", SHARED_LOCK)
                .is_err()
        );
    }

    #[test]
    fn a_hard_link_made_with_makelink_is_the_file_and_must_stay_on_its_volume() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let target = addr_from_bptr(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
                .unwrap(),
        );
        dos.make_link_hard("DH0:sub/hard", target).unwrap();
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "DH0:sub/hard", MODE_OLDFILE)
                .unwrap(),
        );
        assert_eq!(dos.read(fh, 100).unwrap(), b"hello, pktvol");
        dos.close(&mut heap, fh);
        // A link from the host into the image, or from the image onto a
        // lock of the host's, has no one volume to point into.
        assert_eq!(
            dos.make_link_hard("SYS:volamos-link-test", target),
            Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE)
        );
    }

    #[test]
    fn metadata_set_through_a_link_is_the_targets() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        let target = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        dos.make_link_hard("DH0:sub/hard", addr_from_bptr(target))
            .unwrap();
        dos.make_link_soft("DH0:soft", "readme.txt").unwrap();
        for (link, owner, prot) in [
            ("DH0:sub/hard", 0x0001_0002, 0x10),
            ("DH0:soft", 0x0003_0004, 0x20),
        ] {
            dos.dev_set_owner(link, owner).unwrap().unwrap();
            crate::dosprotect::set_protection(&dos, link, prot).unwrap();
            for name in ["DH0:readme.txt", "DH0:sub/hard", "DH0:soft"] {
                examined(&mut dos, &mut heap, &mut mem, name);
                assert_eq!(mem.read_u32(FIB + 224), owner, "{name} via {link}");
                assert_eq!(mem.read_u32(FIB + 116), prot, "{name} via {link}");
            }
            // The hard link's entry in its directory agrees.
            let sub = addr_from_bptr(
                dos.lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
                    .unwrap(),
            );
            let entries = dos.dev_list_dir(sub).unwrap().unwrap();
            let hard = entries.iter().find(|e| e.name == "hard").unwrap();
            assert_eq!((hard.owner, hard.protection), (owner, prot));
            dos.unlock(&mut heap, sub);
        }
    }

    #[test]
    fn a_link_cant_be_made_on_a_read_only_image() {
        let (mut dos, _, _, _) = mounted(false);
        assert_eq!(
            dos.make_link_soft("DH0:l", "readme.txt"),
            Err(err::WRITE_PROTECTED as i32)
        );
    }

    #[test]
    fn a_volume_is_reached_by_its_label_as_well_as_its_mount_name() {
        let (mut dos, mut heap, mut mem, _) = mounted(true);
        // The disk is labelled `TestVol`.
        let by_label = dos
            .lock(&mut heap, &mut mem, "testvol:readme.txt", SHARED_LOCK)
            .expect("the label names the volume, in either case");
        // The canonical name is still the mount name.
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(by_label)).unwrap(),
            "DH0:readme.txt"
        );
        // After `Relabel` the new label is the name, the old label is not, and
        // the mount name still is.
        assert_eq!(dos.dev_relabel("DH0:", "Work"), Some(Ok(())));
        assert!(
            dos.lock(&mut heap, &mut mem, "Work:readme.txt", SHARED_LOCK)
                .is_ok()
        );
        assert!(
            dos.lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
                .is_ok()
        );
        assert!(!dos.names_device_volume("TestVol:readme.txt"));
        assert!(dos.names_device_volume("Work:"));
    }

    #[test]
    fn a_host_volume_or_assign_keeps_a_name_a_label_would_take() {
        let (mut dos, _, _, _) = mounted(true);
        // `SYS:` is a host volume.
        assert_eq!(dos.dev_relabel("DH0:", "SYS"), Some(Ok(())));
        assert!(!dos.names_device_volume("SYS:"), "the host's SYS: wins");
        assert!(dos.names_device_volume("DH0:"));
        // And a guest's assign of that name.
        assert_eq!(dos.dev_relabel("DH0:", "Mine"), Some(Ok(())));
        assert!(dos.names_device_volume("Mine:"));
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("Mine", vec!["SYS:".to_string()]);
        assert!(!dos.names_device_volume("Mine:"), "an assign wins");
    }

    #[test]
    fn a_label_is_refused_by_the_host_resolver_like_a_mount_name() {
        let (mut dos, _, _, _) = mounted(true);
        let probe = |dos: &DosState, name: &str| {
            dos.vfs
                .as_ref()
                .unwrap()
                .resolve_with_amiga_path(name, crate::vfs::ResolveMode::MustExist)
        };
        assert!(matches!(
            probe(&dos, "TestVol:x"),
            Err(crate::vfs::VfsError::DeviceVolume { .. })
        ));
        // Relabel moves the name.
        assert_eq!(dos.dev_relabel("DH0:", "Work"), Some(Ok(())));
        dos.dev_sync_vfs();
        assert!(matches!(
            probe(&dos, "Work:x"),
            Err(crate::vfs::VfsError::DeviceVolume { .. })
        ));
        assert!(!matches!(
            probe(&dos, "TestVol:x"),
            Err(crate::vfs::VfsError::DeviceVolume { .. })
        ));
    }

    #[test]
    fn labels_compare_with_the_international_case_rules() {
        assert!(latin1_eq_ignore_case(b"\xC4pfel", b"\xE4PFEL"));
        assert!(
            !latin1_eq_ignore_case(b"\xD7", b"\xF7"),
            "x and division stay apart"
        );
        assert!(!latin1_eq_ignore_case(b"abc", b"abcd"));
    }
}
