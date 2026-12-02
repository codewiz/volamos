//! The partition table of a disk image (issue #461).
//!
//! A hard-disk image (HDF) usually starts with a Rigid Disk Block: an
//! `RDSK` in one of the first 16 blocks that says how the disk is shaped,
//! lists its partitions (`PART`: a name, a block range, a `DosEnvec` and a
//! DOS type), and may carry the filesystem drivers the disk needs (`FSHD`
//! and `LSEG`: a loadable segment list, the way a ROM that has never heard
//! of the type gets to mount it). A floppy image (ADF) or a bare filesystem
//! has none: its first block is the boot block of the one volume on it.
//!
//! This module reads that with the `amiga-rdb` crate, through [`Source`], a
//! view of a [`BlockDevice`] as that crate's block source. It is read-only:
//! nothing here writes the table, which the guest's own tools (AmiPart,
//! `HDToolBox`) do through `scsi.device`.
//!
//! # What it is for
//!
//! - [`PartitionTable::geometry`] gives `TD_GETGEOMETRY` the disk's own
//!   cylinders, heads and sectors, as the guest's partitioning tools expect
//!   to find them, in place of the translation [`Geometry::for_sectors`]
//!   invents for an image that has none.
//! - [`PartitionTable::partitions`] and [`PartitionTable::drivers`] are what
//!   mounting a partition as a DOS device starts from.
//!
//! # A damaged table is not an error to the disk
//!
//! A disk whose RDB does not parse is still a disk the guest can read and
//! write by sector, and repairing a damaged table is what its partitioning
//! tool is for, so the disk is exposed as it is and [`PartitionTable::read`]
//! says what is wrong, for the caller to report.

use std::io;

use amiga_rdb::{BlockSource, Partition, Rdb, RdbError};

use crate::diskimage::{BlockDevice, Geometry, SECTOR_SIZE};

/// Where the first `RDSK` can be: the blocks `amiga-rdb` looks in.
const RDB_SEARCH_BLOCKS: u64 = amiga_rdb::RDB_LOCATION_LIMIT;

/// A [`BlockDevice`] as `amiga-rdb`'s block source.
pub struct Source<'a, D: BlockDevice + ?Sized>(pub &'a mut D);

impl<D: BlockDevice + ?Sized> BlockSource for Source<'_, D> {
    type Error = io::Error;

    fn block_size(&self) -> usize {
        SECTOR_SIZE as usize
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), io::Error> {
        if lba >= self.0.total_blocks() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "past the end of the disk",
            ));
        }
        self.0.read_blocks(lba, buf)
    }

    fn block_count(&self) -> Option<u64> {
        Some(self.0.total_blocks())
    }
}

/// A disk's Rigid Disk Block, parsed.
#[derive(Debug, Clone)]
pub struct PartitionTable {
    rdb: Rdb,
    /// What `amiga-rdb`'s validation found wrong with a table that parsed:
    /// blocks with two owners, chains that do not end where they should.
    pub issues: Vec<String>,
}

/// A filesystem driver an RDB carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Driver {
    /// The DOS type it serves (`DOS\1` is `0x444F5301`).
    pub dos_type: u32,
    /// `fhb_Version`: major and minor halves.
    pub version: (u16, u16),
    /// The loadable segment list: a hunk executable, as `LoadSeg` reads it.
    pub segments: Vec<u8>,
}

impl PartitionTable {
    /// Reads the table of `dev`: `Ok(None)` if there is none (a floppy
    /// image, or a bare filesystem), `Err` with what is wrong if there is
    /// one that cannot be read.
    pub fn read(dev: &mut (impl BlockDevice + ?Sized)) -> Result<Option<Self>, String> {
        // A disk shorter than the area an RDSK is looked for in cannot be
        // scanned by `Rdb::parse` without reading past its end: look by hand,
        // so that a read that fails after an RDSK was found is a real error.
        let total = dev.total_blocks();
        if total < RDB_SEARCH_BLOCKS && !has_rdsk(dev, total)? {
            return Ok(None);
        }
        match Rdb::parse(&mut Source(dev)) {
            Ok(rdb) => {
                let issues = rdb.validate().iter().map(ToString::to_string).collect();
                Ok(Some(Self { rdb, issues }))
            }
            Err(RdbError::NoRdsk) => Ok(None),
            Err(RdbError::BlockBytesMismatch { block_bytes, .. }) => Err(format!(
                "the disk's RDB has {block_bytes}-byte blocks, and only {SECTOR_SIZE}-byte blocks \
                 are supported"
            )),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The partitions, in the order of the table's chain.
    pub fn partitions(&self) -> &[Partition] {
        &self.rdb.partitions
    }

    /// The disk's cylinders, heads and sectors per track as the RDB gives
    /// them, if they are a shape the disk can have: not zero, and not more
    /// blocks than the disk holds.
    pub fn geometry(&self, total_sectors: u64) -> Option<Geometry> {
        let (cylinders, heads, track_sectors) =
            (self.rdb.cylinders, self.rdb.heads, self.rdb.sectors);
        let blocks = u64::from(cylinders) * u64::from(heads) * u64::from(track_sectors);
        (blocks > 0 && blocks <= total_sectors).then_some(Geometry {
            sector_size: SECTOR_SIZE,
            total_sectors,
            cylinders,
            heads,
            track_sectors,
        })
    }

    /// The filesystem drivers the disk carries, each read out of its `LSEG`
    /// chain. The bytes are as `amiga-rdb` 0.4.1 reassembles them, padded
    /// with zeros to a whole number of blocks: what follows the last hunk
    /// of a hunk file is not read by `LoadSeg`. A driver whose chain cannot
    /// be read is left out, with the reason in the returned list of
    /// problems.
    pub fn drivers(&self, dev: &mut (impl BlockDevice + ?Sized)) -> (Vec<Driver>, Vec<String>) {
        let (mut drivers, mut problems) = (Vec::new(), Vec::new());
        for fshd in &self.rdb.filesystems {
            match self.rdb.load_filesystem(fshd, &mut Source(&mut *dev)) {
                Ok(segments) => drivers.push(Driver {
                    dos_type: fshd.dos_type,
                    version: (fshd.version_major(), fshd.version_minor()),
                    segments,
                }),
                Err(e) => problems.push(format!(
                    "the driver for {:#010x} can't be read: {e}",
                    fshd.dos_type
                )),
            }
        }
        (drivers, problems)
    }
}

/// Whether any of the first `blocks` blocks of `dev` is an RDSK.
fn has_rdsk(dev: &mut (impl BlockDevice + ?Sized), blocks: u64) -> Result<bool, String> {
    let mut block = [0u8; SECTOR_SIZE as usize];
    for lba in 0..blocks {
        dev.read_blocks(lba, &mut block)
            .map_err(|e| format!("can't read block {lba} of the disk: {e}"))?;
        if block[..4] == *b"RDSK" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The geometry to report for `dev`: its RDB's if it has one it can use, and
/// otherwise the one [`Geometry::for_sectors`] makes up.
pub fn geometry_of(dev: &mut (impl BlockDevice + ?Sized)) -> Geometry {
    let total = dev.total_blocks();
    PartitionTable::read(dev)
        .ok()
        .flatten()
        .and_then(|table| table.geometry(total))
        .unwrap_or_else(|| Geometry::for_sectors(total))
}

/// Disks with an RDB on them, for the tests of this module and of the
/// device layer.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::diskimage::MemBlockDevice;
    use amiga_rdb::{BlockSink, FileSystemSpec, PartitionSpec, RdbBuilder};

    pub const DOS1: u32 = 0x444F_5301;
    pub const MB: u64 = 1024 * 1024;

    /// `amiga-rdb`'s write seam, over an in-memory disk.
    struct Sink<'a>(&'a mut MemBlockDevice);

    impl BlockSink for Sink<'_> {
        type Error = io::Error;

        fn block_size(&self) -> usize {
            SECTOR_SIZE as usize
        }

        fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), io::Error> {
            self.0.write_blocks(lba, buf)
        }

        fn block_count(&self) -> Option<u64> {
            Some(self.0.total_blocks())
        }
    }

    /// A 16 MiB disk with `DH0` (4 MiB) and `DH1` (the next 2 MiB), and
    /// optionally a driver for `DOS\1`.
    pub fn disk(drivers: Vec<FileSystemSpec>) -> MemBlockDevice {
        disk_of(&[("DH0", 4, DOS1), ("DH1", 2, DOS1)], drivers)
    }

    /// A 16 MiB disk with the partitions `(drive name, size in MiB, DosType)`,
    /// one after another, and optionally drivers.
    pub fn disk_of(parts: &[(&str, u64, u32)], drivers: Vec<FileSystemSpec>) -> MemBlockDevice {
        let mut dev = MemBlockDevice::new(16 * MB / 512, false);
        let mut layout = RdbBuilder::for_size(16 * MB, 512).unwrap();
        for &(name, mib, dos_type) in parts {
            layout = layout.partition(
                PartitionSpec::by_size(mib * MB)
                    .named(name)
                    .dos_type(dos_type),
            );
        }
        for d in drivers {
            layout = layout.filesystem(d);
        }
        layout.build(&mut Sink(&mut dev)).expect("a valid layout");
        dev
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{DOS1, MB, disk};
    use super::*;
    use crate::diskimage::MemBlockDevice;
    use amiga_rdb::FileSystemSpec;

    #[test]
    fn a_disk_with_an_rdb_has_its_partitions() {
        let mut dev = disk(vec![]);
        let table = PartitionTable::read(&mut dev).unwrap().expect("a table");
        let got: Vec<(&str, u32)> = table
            .partitions()
            .iter()
            .map(|p| (p.name.as_str(), p.dos_type))
            .collect();
        assert_eq!(got, [("DH0", DOS1), ("DH1", DOS1)]);
        let [dh0, dh1] = table.partitions() else {
            panic!("two")
        };
        assert_eq!(dh0.block_len * 512, 4 * MB, "DH0 is 4 MiB");
        assert_eq!(dh1.block_len * 512, 2 * MB);
        assert!(
            dh1.start_lba >= dh0.start_lba + dh0.block_len,
            "one after the other"
        );
        assert!(table.issues.is_empty(), "{:?}", table.issues);
    }

    #[test]
    fn a_floppy_image_or_a_blank_disk_has_no_table() {
        // An 880 KiB ADF with a boot block, as `DOS\0` has.
        let mut adf = MemBlockDevice::new(1760, false);
        let mut boot = vec![0u8; 512];
        boot[..4].copy_from_slice(b"DOS\0");
        adf.write_blocks(0, &boot).unwrap();
        assert!(PartitionTable::read(&mut adf).unwrap().is_none());
        // A blank disk, and one shorter than the area the table is looked for in.
        assert!(
            PartitionTable::read(&mut MemBlockDevice::new(4096, false))
                .unwrap()
                .is_none()
        );
        assert!(
            PartitionTable::read(&mut MemBlockDevice::new(4, false))
                .unwrap()
                .is_none()
        );
    }

    /// The first block of `dev` whose first four bytes are `id`.
    fn find_block(dev: &mut MemBlockDevice, id: &[u8; 4]) -> u64 {
        let mut block = vec![0u8; 512];
        (0..dev.total_blocks())
            .find(|&lba| {
                dev.read_blocks(lba, &mut block).unwrap();
                block[..4] == *id
            })
            .expect("a block with that id")
    }

    #[test]
    fn a_damaged_partition_block_is_reported_and_does_not_hide_the_disk() {
        let mut dev = disk(vec![]);
        let at = find_block(&mut dev, b"PART");
        let mut block = vec![0u8; 512];
        dev.read_blocks(at, &mut block).unwrap();
        block[100] ^= 0xFF;
        dev.write_blocks(at, &block).unwrap();
        let err = PartitionTable::read(&mut dev).unwrap_err();
        assert!(err.to_lowercase().contains("checksum"), "{err}");
        // The disk is still there, with the geometry made up for a raw image.
        assert_eq!(
            geometry_of(&mut dev),
            Geometry::for_sectors(dev.total_blocks())
        );
    }

    #[test]
    fn an_rdsk_whose_checksum_is_wrong_is_not_one() {
        // As a ROM sees it: a block that does not check out is not an RDSK,
        // so the disk has no table.
        let mut dev = disk(vec![]);
        let at = find_block(&mut dev, b"RDSK");
        let mut block = vec![0u8; 512];
        dev.read_blocks(at, &mut block).unwrap();
        block[100] ^= 0xFF;
        dev.write_blocks(at, &block).unwrap();
        assert!(PartitionTable::read(&mut dev).unwrap().is_none());
    }

    #[test]
    fn the_rdbs_own_geometry_is_the_disks_when_it_fits() {
        let mut dev = disk(vec![]);
        let table = PartitionTable::read(&mut dev).unwrap().unwrap();
        let total = dev.total_blocks();
        let g = table.geometry(total).expect("a usable shape");
        assert_eq!((g.sector_size, g.total_sectors), (512, total));
        assert!(g.cylinders * g.heads * g.track_sectors > 0);
        assert!(u64::from(g.cylinders * g.heads * g.track_sectors) <= total);
        assert_eq!(geometry_of(&mut dev), g);
        // On a disk shorter than the geometry says, it is not used.
        assert_eq!(table.geometry(10), None);
    }

    #[test]
    fn a_driver_in_the_rdb_is_read_back_whole() {
        // 1000 bytes: two LSEG blocks, the second only partly full.
        let binary: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let mut dev = disk(vec![
            FileSystemSpec::new(DOS1, binary.clone()).version(47, 1),
        ]);
        let table = PartitionTable::read(&mut dev).unwrap().unwrap();
        let (drivers, problems) = table.drivers(&mut dev);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(drivers.len(), 1);
        let d = &drivers[0];
        assert_eq!((d.dos_type, d.version), (DOS1, (47, 1)));
        assert!(
            d.segments.starts_with(&binary),
            "the bytes it was written with"
        );
        assert!(
            d.segments[binary.len()..].iter().all(|&b| b == 0),
            "then the padding of its last block"
        );
        let (none, _) = PartitionTable::read(&mut disk(vec![]))
            .unwrap()
            .unwrap()
            .drivers(&mut dev);
        assert!(none.is_empty());
    }
}
