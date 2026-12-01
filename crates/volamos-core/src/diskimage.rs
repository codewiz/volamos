//! Disk images for `scsi.device` (issue #461): what sits under a unit.
//!
//! [`BlockDevice`] is the host side of one disk -- 512-byte blocks read
//! and written by number -- with no knowledge of the guest. [`DiskImage`]
//! backs it with a host file (a raw ADF/HDF/hard-disk image, sparse files
//! included), [`MemBlockDevice`] with memory, for the unit tests of the
//! command layer in [`crate::scsidev`]. [`DiskImageSpec`] is the parsed
//! form of a `-D`/`--disk` argument or `DISK=` config value,
//! `IMAGE[,rw][,ro][,unit=N]`.
//!
//! # Safety first
//!
//! An image is **read-only unless `,rw` is given** (as amitools' `--disk`
//! and Copperline's `[[filesys]]` do), and the host file is locked for as
//! long as the device holds it -- shared when read-only, exclusive when
//! writable -- so two volamos processes (or volamos and an emulator that
//! locks) cannot write one image at once. A lock that cannot be taken is an
//! error naming the file, not a silent unlocked open.
//!
//! # Geometry
//!
//! [`Geometry::for_sectors`] invents a CHS geometry for a raw image, which
//! has none: an 880 KiB image is a floppy (80 cylinders, 2 heads, 11
//! sectors), anything else gets 16 heads and 63 sectors, the usual
//! translation for a hard disk. Only `TD_GETGEOMETRY` and `MODE SENSE`
//! report it; transfers are by block number.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The only block size stage 1 offers, as on every Amiga disk.
pub const SECTOR_SIZE: u32 = 512;

/// Sectors on an 880 KiB double-density floppy image (80 x 2 x 11).
const ADF_SECTORS: u64 = 80 * 2 * 11;

/// A disk's shape, as `TD_GETGEOMETRY` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub sector_size: u32,
    pub total_sectors: u64,
    pub cylinders: u32,
    pub heads: u32,
    pub track_sectors: u32,
}

impl Geometry {
    /// The geometry of a raw image of `total_sectors` 512-byte sectors.
    pub fn for_sectors(total_sectors: u64) -> Self {
        let (heads, track_sectors) = if total_sectors == ADF_SECTORS {
            (2, 11)
        } else {
            (16, 63)
        };
        let per_cylinder = u64::from(heads * track_sectors);
        Self {
            sector_size: SECTOR_SIZE,
            total_sectors,
            cylinders: u32::try_from(total_sectors.div_ceil(per_cylinder)).unwrap_or(u32::MAX),
            heads,
            track_sectors,
        }
    }

    /// Sectors per cylinder (`dg_CylSectors`).
    pub fn cyl_sectors(&self) -> u32 {
        self.heads * self.track_sectors
    }
}

/// One disk, in blocks of [`SECTOR_SIZE`] bytes.
pub trait BlockDevice {
    fn total_blocks(&self) -> u64;
    fn read_only(&self) -> bool;
    /// Fills `buf` (a whole number of blocks) from block `lba` on. The
    /// caller has checked the range.
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Writes `buf` (a whole number of blocks) at block `lba`. The caller
    /// has checked the range and that the disk is writable.
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> io::Result<()>;
    /// Makes written blocks durable (`CMD_UPDATE`, `SYNCHRONIZE CACHE`).
    fn sync(&mut self) -> io::Result<()>;
}

/// Lets a boxed disk stand where a sized one is needed (to share it).
impl BlockDevice for Box<dyn BlockDevice> {
    fn total_blocks(&self) -> u64 {
        (**self).total_blocks()
    }
    fn read_only(&self) -> bool {
        (**self).read_only()
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_blocks(lba, buf)
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
        (**self).write_blocks(lba, buf)
    }
    fn sync(&mut self) -> io::Result<()> {
        (**self).sync()
    }
}

/// A disk shared between the runtime and the nested runtimes its
/// `System()`/`Execute()` calls start (they have their own guest memory,
/// but one disk): single-threaded, so a plain `RefCell`.
pub type SharedBlockDevice = std::rc::Rc<std::cell::RefCell<dyn BlockDevice>>;

/// A disk image held in a host file.
pub struct DiskImage {
    file: File,
    path: PathBuf,
    blocks: u64,
    read_only: bool,
}

impl DiskImage {
    /// Opens and locks `path`. A size that is not a whole number of
    /// blocks loses its tail; an image with no whole block is an error.
    pub fn open(path: &Path, read_only: bool) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|e| format!("can't open disk image {}: {e}", path.display()))?;
        let locked = if read_only {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        locked.map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => {
                format!("disk image {} is in use by another process", path.display())
            }
            std::fs::TryLockError::Error(e) => {
                format!("can't lock disk image {}: {e}", path.display())
            }
        })?;
        let len = file
            .metadata()
            .map_err(|e| format!("can't read the size of {}: {e}", path.display()))?
            .len();
        let blocks = len / u64::from(SECTOR_SIZE);
        if blocks == 0 {
            return Err(format!(
                "disk image {} is smaller than one {SECTOR_SIZE}-byte block",
                path.display()
            ));
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
            blocks,
            read_only,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl BlockDevice for DiskImage {
    fn total_blocks(&self) -> u64 {
        self.blocks
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file
            .seek(SeekFrom::Start(lba * u64::from(SECTOR_SIZE)))?;
        self.file.read_exact(buf)
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
        self.file
            .seek(SeekFrom::Start(lba * u64::from(SECTOR_SIZE)))?;
        self.file.write_all(buf)
    }

    fn sync(&mut self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        self.file.sync_data()
    }
}

/// A disk in memory, for tests.
pub struct MemBlockDevice {
    data: Vec<u8>,
    read_only: bool,
    /// Fails every transfer with an I/O error, to test the error paths.
    pub fail_io: bool,
}

impl MemBlockDevice {
    /// A zeroed disk of `blocks` blocks.
    pub fn new(blocks: u64, read_only: bool) -> Self {
        Self {
            data: vec![0; (blocks * u64::from(SECTOR_SIZE)) as usize],
            read_only,
            fail_io: false,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}

impl BlockDevice for MemBlockDevice {
    fn total_blocks(&self) -> u64 {
        self.data.len() as u64 / u64::from(SECTOR_SIZE)
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.fail_io {
            return Err(io::Error::other("injected read failure"));
        }
        let start = (lba * u64::from(SECTOR_SIZE)) as usize;
        buf.copy_from_slice(&self.data[start..start + buf.len()]);
        Ok(())
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> io::Result<()> {
        if self.fail_io {
            return Err(io::Error::other("injected write failure"));
        }
        let start = (lba * u64::from(SECTOR_SIZE)) as usize;
        self.data[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A parsed `-D`/`--disk` argument: `IMAGE[,rw][,ro][,removable][,unit=N]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskImageSpec {
    pub path: PathBuf,
    /// Read-only unless the spec said `rw`.
    pub read_only: bool,
    /// The `scsi.device` unit to give it, or the next free one.
    pub unit: Option<u32>,
    /// `,removable`: the unit's media can be ejected and inserted.
    pub removable: bool,
}

/// The highest unit number accepted: `scsi.device` encodes target in the
/// ones digit, LUN in the tens and controller board in the hundreds
/// (`devices/scsidisk.h`), and a unit of 100 or more names another board,
/// which `OpenDevice` answers with `HFERR_NoBoard`. The units a `-D` can
/// name are those of board 0.
pub const MAX_UNIT: u32 = 99;

impl DiskImageSpec {
    /// Parses the argument. The image path is everything before the first
    /// comma, so a path with a comma in it can't be named here.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut fields = spec.split(',');
        let path = fields.next().unwrap_or_default();
        if path.is_empty() {
            return Err("a disk image needs a file name: IMAGE[,rw][,unit=N]".to_string());
        }
        let mut read_only = true;
        let mut unit = None;
        let mut removable = false;
        for option in fields {
            match option {
                "rw" => read_only = false,
                "ro" => read_only = true,
                "removable" => removable = true,
                _ => {
                    let number = option.strip_prefix("unit=").ok_or_else(|| {
                        format!(
                            "unknown disk option {option:?} (expected rw, ro, removable or unit=N)"
                        )
                    })?;
                    let number: u32 = number
                        .parse()
                        .map_err(|_| format!("bad unit number {number:?} in {spec:?}"))?;
                    if number > MAX_UNIT {
                        return Err(format!(
                            "unit {number} is out of range (0..={MAX_UNIT}): a unit of 100 or \
                             more names another controller board"
                        ));
                    }
                    unit = Some(number);
                }
            }
        }
        Ok(Self {
            path: PathBuf::from(path),
            read_only,
            unit,
            removable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spec_defaults_to_read_only_with_the_next_free_unit() {
        let spec = DiskImageSpec::parse("disk.hdf").unwrap();
        assert_eq!(spec.path, PathBuf::from("disk.hdf"));
        assert!(spec.read_only);
        assert_eq!(spec.unit, None);
    }

    #[test]
    fn a_spec_takes_rw_and_unit_options() {
        let spec = DiskImageSpec::parse("a.hdf,rw,unit=3,removable").unwrap();
        assert!(!spec.read_only);
        assert_eq!(spec.unit, Some(3));
        assert!(spec.removable);
        assert!(!DiskImageSpec::parse("a.hdf").unwrap().removable);
        assert!(DiskImageSpec::parse("a.hdf,rw,ro").unwrap().read_only);
    }

    #[test]
    fn a_bad_spec_is_an_error_naming_the_problem() {
        assert!(DiskImageSpec::parse("").is_err());
        assert!(DiskImageSpec::parse(",rw").is_err());
        assert!(
            DiskImageSpec::parse("a.hdf,wibble")
                .unwrap_err()
                .contains("wibble")
        );
        assert!(DiskImageSpec::parse("a.hdf,unit=x").is_err());
        assert!(DiskImageSpec::parse("a.hdf,unit=100").is_err());
    }

    #[test]
    fn an_880k_image_is_a_floppy_and_others_get_16_by_63() {
        let adf = Geometry::for_sectors(1760);
        assert_eq!((adf.cylinders, adf.heads, adf.track_sectors), (80, 2, 11));
        let hd = Geometry::for_sectors(16 * 63 * 100 + 5);
        assert_eq!((hd.heads, hd.track_sectors), (16, 63));
        assert_eq!(hd.cylinders, 101, "a partial last cylinder still counts");
        assert_eq!(hd.cyl_sectors(), 16 * 63);
    }

    #[test]
    fn a_file_image_reads_and_writes_blocks_and_locks_the_file() {
        let dir = std::env::temp_dir().join(format!("volamos-diskimage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img");
        std::fs::write(&path, vec![0u8; 4 * 512 + 100]).unwrap();

        let mut image = DiskImage::open(&path, false).unwrap();
        assert_eq!(image.total_blocks(), 4, "the partial block is dropped");
        image.write_blocks(2, &[7u8; 512]).unwrap();
        let mut back = [0u8; 512];
        image.read_blocks(2, &mut back).unwrap();
        assert_eq!(back, [7u8; 512]);
        assert!(
            DiskImage::open(&path, false)
                .err()
                .is_some_and(|e| e.contains("in use")),
            "a writable image is locked exclusively"
        );
        drop(image);
        assert!(DiskImage::open(&path, true).unwrap().read_only());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_image_smaller_than_a_block_is_refused() {
        let dir =
            std::env::temp_dir().join(format!("volamos-diskimage-tiny-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tiny");
        std::fs::write(&path, [0u8; 100]).unwrap();
        assert!(
            DiskImage::open(&path, true)
                .err()
                .unwrap()
                .contains("smaller")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
