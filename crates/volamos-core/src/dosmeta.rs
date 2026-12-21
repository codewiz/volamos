//! `.uaem` metadata sidecars: a host-filesystem-side, one-line text file
//! (`<name>.uaem`, a sibling of the object it describes) storing
//! Amiga-specific metadata a plain host file/directory can't represent
//! on its own: protection bits, the AmigaDOS modification date, and a
//! comment.
//!
//! This is the FS-UAE/Amiberry/Copperline-shared sidecar convention,
//! not invented by this runtime -- the format below is taken from an
//! independently-built reference implementation
//! (`~/src/amisnap/src/amiga/applyuaem.c`/`tools/amisnap_reader.py`),
//! itself checked against real captured Copperline `.uaem` output. This
//! runtime's own [`read_sidecar`]/[`write_sidecar`] are therefore
//! interoperable with those tools' sidecars, not a private format only
//! this runtime understands (unlike, say, `crate::dospattern`'s
//! tokenized encoding, which nothing outside this runtime ever reads).
//!
//! # Format
//!
//! One line:
//!
//! ```text
//! HSPARWED YYYY-MM-DD HH:MM:SS.CC optional comment to end of line
//! ```
//!
//! - The 8-character protection-flag string: `h`/`s`/`p`/`a` (`FIBB_HOLD`/
//!   `SCRIPT`/`PURE`/`ARCHIVE`, bits 7-4 of `fib_Protection`) show their
//!   letter when *set* (active-high); `r`/`w`/`e`/`d` (`FIBB_READ`/
//!   `WRITE`/`EXECUTE`/`DELETE`, bits 3-0) show theirs when *clear*
//!   (active-low -- the classic "shown inverted" AmigaDOS convention
//!   `List`/`Dir` already display). `-` where a letter isn't shown.
//! - A space, then the `DateStamp` as `YYYY-MM-DD HH:MM:SS.CC` (`CC` is
//!   centiseconds, i.e. `ds_Tick / 2` -- ticks are 1/50s units,
//!   centiseconds are 1/100s).
//! - An optional space-then-comment, to end of line (absent = no
//!   comment). `\n`-terminated.
//!
//! # Where they are off
//!
//! [`crate::vfs::Vfs::sidecars_enabled`] says whether a path keeps them
//! (`--no-sidecars`, issue #684). Where it does not, [`read_or_host_date`]
//! ignores a sidecar that is there, [`write_sidecar_if`] writes nothing and
//! succeeds, and `Delete`, `Rename` and the listings leave the files alone.
//!
//! # Scope
//!
//! [`read_sidecar`]/[`write_sidecar`] are the only two entry points;
//! callers decide *when* to read/write one. `crate::doslock`'s
//! `fill_fib` reads one on every `Examine`/`ExNext`/`MatchFirst`,
//! falling back to this runtime's previous all-default behavior
//! (`fib_Protection == 0`, the AmigaOS epoch, no comment) when none
//! exists -- a missing sidecar is not an error, just "no metadata
//! recorded yet". `crate::dosprotect`'s `SetProtection` and this
//! module's own `SetComment` handler write one, merging onto whatever
//! was already there (so setting the comment doesn't clobber
//! previously-set protection bits, and vice versa).
//!
//! Reading a fixed `DateStamp` (from a sidecar someone else wrote, not
//! this runtime deriving it from host mtime) doesn't reintroduce the
//! non-determinism `crate::doslock`'s module docs deliberately avoid --
//! a sidecar's own date field is explicit, checked-in data, not a
//! live filesystem timestamp.

use crate::utility::{days_to_ymd, ymd_to_days};
use std::path::{Path, PathBuf};

/// `(bitmask, lowercase display letter, active_high)` in left-to-right
/// display order -- taken from `~/src/amisnap`'s independently
/// reverse-engineered table (itself checked against real captured
/// Copperline `.uaem` output), not re-derived from the bit names alone.
const PROT_ORDER: [(u32, u8, bool); 8] = [
    (0x80, b'h', true),
    (0x40, b's', true),
    (0x20, b'p', true),
    (0x10, b'a', true),
    (0x08, b'r', false),
    (0x04, b'w', false),
    (0x02, b'e', false),
    (0x01, b'd', false),
];

/// One `.uaem` sidecar's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Meta {
    /// `fib_Protection`'s low 8 bits (`FIBB_HOLD`..`FIBB_DELETE`).
    pub prot: u32,
    /// `(ds_Days, ds_Minute, ds_Tick)`.
    pub date: (i32, i32, i32),
    /// `fib_Comment`, if the sidecar had one.
    pub comment: Option<Vec<u8>>,
}

/// `host_path`'s sidecar metadata if it has one, else defaults whose
/// `date` is the host file's own modification time (issue #287).
///
/// **Use this rather than `read_sidecar(..).unwrap_or_default()`** for
/// anything that reads *or* writes metadata. `Meta::default()`'s date
/// is the AmigaOS epoch, and since `fib_Date` prefers any existing
/// sidecar over the host mtime, a caller that defaults-then-writes
/// turns a file with a real date into one stamped 01-Jan-78 --
/// re-creating exactly the bug #287 fixed, through a different door.
/// `SetProtection` and `SetComment` both did this (found in review of
/// the #287 fix): `Protect foo +r` or `Filenote foo "x"` on a file with
/// no sidecar silently reset its date.
///
/// The host mtime is a *better* default than the epoch for readers too
/// -- it is what `fill_fib` and `ExAll` report -- so there is no caller
/// that wants the plain `Default`.
///
/// `enabled` is [`crate::vfs::Vfs::sidecars_enabled`] for `host_path`: when it is
/// `false` any sidecar there is ignored and the answer is the host defaults.
pub(crate) fn read_or_host_date(host_path: &std::path::Path, enabled: bool) -> Meta {
    enabled
        .then(|| read_sidecar(host_path))
        .flatten()
        .unwrap_or_else(|| Meta {
            date: crate::dosdate::datestamp_for_host_path(host_path),
            ..Default::default()
        })
}

/// [`write_sidecar`] when `enabled` ([`crate::vfs::Vfs::sidecars_enabled`]),
/// and otherwise nothing, successfully: a program that changes protection,
/// comment or date where sidecars are off is told it worked and nothing is
/// kept.
pub(crate) fn write_sidecar_if(enabled: bool, target: &Path, meta: &Meta) -> std::io::Result<()> {
    if enabled {
        write_sidecar(target, meta)
    } else {
        Ok(())
    }
}

impl Default for Meta {
    /// This runtime's previous all-default behavior, for a target with
    /// no sidecar yet: no protection bits set, the AmigaOS epoch, no
    /// comment.
    fn default() -> Self {
        Meta {
            prot: 0,
            date: (0, 0, 0),
            comment: None,
        }
    }
}

/// The sidecar path for `target` (a sibling file, `<target>.uaem`).
pub(crate) fn sidecar_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(".uaem");
    PathBuf::from(s)
}

/// Whether `file_name` (a single path component, not a full path) is
/// itself a `.uaem` sidecar. Real FS-UAE/Amiberry/Copperline hide these
/// from the emulated Amiga's own directory listings entirely -- they're
/// a host-side implementation detail of the mount, not a real Amiga
/// file -- so every directory-listing site in this runtime
/// (`crate::doslock`'s `Examine`/`ExNext`, `crate::dosanchor`'s
/// `MatchFirst`/`MatchNext`) filters entries with this before exposing
/// them to the guest.
pub(crate) fn is_sidecar_name(file_name: &str) -> bool {
    file_name.ends_with(".uaem")
}
/// Whether `file_name` would be a sidecar on a host whose names ignore case
/// (macOS, Windows): what the guest may not create as a link or rename onto.
pub(crate) fn is_sidecar_name_any_case(file_name: &str) -> bool {
    file_name.len() >= 5
        && file_name.is_char_boundary(file_name.len() - 5)
        && file_name[file_name.len() - 5..].eq_ignore_ascii_case(".uaem")
}

fn prot_to_flags(prot: u32) -> [u8; 8] {
    let mut out = [b'-'; 8];
    for (i, &(mask, letter, active_high)) in PROT_ORDER.iter().enumerate() {
        let bit_set = prot & mask != 0;
        let show = if active_high { bit_set } else { !bit_set };
        if show {
            out[i] = letter;
        }
    }
    out
}

fn flags_to_prot(flags: &[u8]) -> u32 {
    let mut prot = 0u32;
    for (i, &(mask, letter, active_high)) in PROT_ORDER.iter().enumerate() {
        let present = flags.get(i) == Some(&letter);
        let bit_set = if active_high { present } else { !present };
        if bit_set {
            prot |= mask;
        }
    }
    prot
}

fn format_timestamp(days: i32, minute: i32, tick: i32) -> String {
    // `SetFileDate` takes a guest `DateStamp` verbatim. Out-of-range
    // fields (a minute of 6000, a year past 9999) made the line longer
    // than `parse_timestamp`'s fixed 22 bytes, so the whole sidecar --
    // protection bits and comment included -- read back as corrupt
    // (issue #362). Clamp to what a `DateStamp` can mean and the format
    // can hold: minutes 0..1440, ticks 0..3000, years up to 9999.
    let max_days = ymd_to_days(9999, 12, 31) as i32;
    let days = days.clamp(0, max_days);
    let minute = minute.clamp(0, 24 * 60 - 1);
    let tick = tick.clamp(0, 60 * 50 - 1);
    let (year, month, mday) = days_to_ymd(days as u32);
    let hour = minute / 60;
    let min = minute % 60;
    let sec = tick / 50;
    let cc = (tick % 50) * 2;
    format!("{year:04}-{month:02}-{mday:02} {hour:02}:{min:02}:{sec:02}.{cc:02}")
}

/// Parses `"YYYY-MM-DD HH:MM:SS.CC"` (exactly 22 bytes) into
/// `(ds_Days, ds_Minute, ds_Tick)`. `None` if it doesn't match.
fn parse_timestamp(s: &[u8]) -> Option<(i32, i32, i32)> {
    if s.len() != 22 {
        return None;
    }
    let digit = |i: usize| -> Option<u32> {
        let c = *s.get(i)?;
        if c.is_ascii_digit() {
            Some(u32::from(c - b'0'))
        } else {
            None
        }
    };
    if s[4] != b'-'
        || s[7] != b'-'
        || s[10] != b' '
        || s[13] != b':'
        || s[16] != b':'
        || s[19] != b'.'
    {
        return None;
    }
    let year = digit(0)? * 1000 + digit(1)? * 100 + digit(2)? * 10 + digit(3)?;
    let month = digit(5)? * 10 + digit(6)?;
    let mday = digit(8)? * 10 + digit(9)?;
    let hour = digit(11)? * 10 + digit(12)?;
    let min = digit(14)? * 10 + digit(15)?;
    let sec = digit(17)? * 10 + digit(18)?;
    let cc = digit(20)? * 10 + digit(21)?;
    let days = ymd_to_days(year, month, mday) as i32;
    let minute = (hour * 60 + min) as i32;
    let tick = (sec * 50 + cc / 2) as i32;
    Some((days, minute, tick))
}

/// How much of a sidecar is read: a line is `31` bytes and a comment, which an
/// `fib_Comment` caps at 79; this leaves room for a long one made elsewhere.
const MAX_SIDECAR_BYTES: u64 = 4096;

/// Reads `target`'s `.uaem` sidecar, if any. `None` (not an error) if
/// no sidecar exists, or it can't be parsed (corrupt/foreign file --
/// fails closed rather than propagating a host I/O error into an
/// AmigaDOS `IoErr()` for what's an optional enhancement).
pub(crate) fn read_sidecar(target: &Path) -> Option<Meta> {
    let sidecar = sidecar_path(target);
    if is_symlink(&sidecar) {
        return None;
    }
    // Only the first line is used, and a hostile host tree may hold anything
    // under this name: a regular file, and no more than a line's worth of it.
    let mut raw = Vec::new();
    // Looked at before it is opened: opening a FIFO for reading waits for a
    // writer, and a device may never end.
    if !std::fs::metadata(&sidecar).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(&sidecar).ok()?;
    std::io::Read::read_to_end(&mut std::io::Read::take(file, MAX_SIDECAR_BYTES), &mut raw).ok()?;
    let line_end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let mut line = &raw[..line_end];
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    if line.len() < 31 {
        return None;
    }
    let flags = &line[0..8];
    if line[8] != b' ' {
        return None;
    }
    let (days, minute, tick) = parse_timestamp(&line[9..31])?;
    let comment = if line.len() > 31 && line[31] == b' ' {
        Some(line[32..].to_vec())
    } else {
        None
    };
    Some(Meta {
        prot: flags_to_prot(flags),
        date: (days, minute, tick),
        comment,
    })
}

/// Writes/overwrites `target`'s `.uaem` sidecar.
pub(crate) fn write_sidecar(target: &Path, meta: &Meta) -> std::io::Result<()> {
    let flags = prot_to_flags(meta.prot);
    // Bytes, not text: a comment is whatever the guest gave (Latin-1, say),
    // and read_sidecar returns the same bytes.
    let mut line = flags.to_vec();
    line.push(b' ');
    line.extend_from_slice(format_timestamp(meta.date.0, meta.date.1, meta.date.2).as_bytes());
    if let Some(comment) = &meta.comment {
        line.push(b' ');
        line.extend_from_slice(comment);
    }
    line.push(b'\n');
    let sidecar = sidecar_path(target);
    // A sidecar that is a soft link would send this write to wherever it
    // points -- a file on a read-only volume, say -- past every
    // `check_writable` the caller made on `target` itself. The guest can
    // plant one with `MakeLink`, so it is refused here, at the one place
    // that writes them.
    if is_symlink(&sidecar) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "a .uaem sidecar may not be a link",
        ));
    }
    std::fs::write(sidecar, line)
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_or_host_date_defaults_the_date_to_the_host_mtime() {
        // The chokepoint that stops issue #287 being re-introduced by
        // a caller that defaults-then-writes.
        let tmp = TempDir::new("read-or-host-date");
        let target = tmp.path().join("f.txt");
        std::fs::write(&target, b"x").unwrap();
        let meta = read_or_host_date(&target, true);
        assert_ne!(meta.date, (0, 0, 0), "not the epoch");
        assert_eq!(
            meta.prot,
            Meta::default().prot,
            "other fields still default"
        );
        assert_eq!(meta.comment, None);

        // A sidecar still wins outright.
        write_sidecar(
            &target,
            &Meta {
                prot: 0x5,
                date: (99, 1, 2),
                comment: Some(b"c".to_vec()),
            },
        )
        .unwrap();
        assert_eq!(read_or_host_date(&target, true).date, (99, 1, 2));
        // Sidecars off: the sidecar is there but is not read.
        assert_ne!(read_or_host_date(&target, false).date, (99, 1, 2));
    }

    #[test]
    fn read_or_host_date_on_a_missing_path_is_all_defaults() {
        let meta = read_or_host_date(std::path::Path::new("/nonexistent/volamos/287"), true);
        assert_eq!(meta.date, (0, 0, 0));
        assert_eq!(meta.prot, 0);
    }
    use std::fs;
    use std::path::PathBuf as StdPathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: StdPathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosmeta-test-{tag}-{pid}-{n}"));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn prot_to_flags_matches_the_real_captured_example() {
        // "prot=0x11 -- ARCHIVE|DELETE -- produced '---arwe-'" per
        // amisnap_reader.py's own comment, confirmed against real
        // captured Copperline output.
        assert_eq!(&prot_to_flags(0x11), b"---arwe-");
    }

    #[test]
    fn flags_to_prot_round_trips_through_prot_to_flags() {
        for prot in [0u32, 0x11, 0xFF, 0x80, 0x08, 0xAB] {
            let flags = prot_to_flags(prot);
            assert_eq!(
                flags_to_prot(&flags),
                prot,
                "round trip failed for {prot:#x}"
            );
        }
    }

    #[test]
    fn timestamp_round_trips() {
        // mins=123, ticks=7 -> "02:03:00.14": 123 = 2*60+3, 7*2=14 --
        // the same worked example amisnap_reader.py's own docstring
        // verifies "the hard way" against a real captured sample.
        let s = format_timestamp(0, 123, 7);
        assert_eq!(s, "1978-01-01 02:03:00.14");
        assert_eq!(parse_timestamp(s.as_bytes()), Some((0, 123, 7)));
    }

    #[cfg(unix)]
    #[test]
    fn a_sidecar_that_is_a_link_is_neither_written_nor_read() {
        let tmp = TempDir::new("sidecar-link");
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"keep").unwrap();
        let target = tmp.path().join("f.txt");
        fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&victim, sidecar_path(&target)).unwrap();

        let meta = Meta {
            prot: 0,
            date: (1, 2, 3),
            comment: None,
        };
        let err = write_sidecar(&target, &meta).expect_err("must refuse");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert!(read_sidecar(&target).is_none());
    }

    #[test]
    fn read_sidecar_parses_the_real_amisnap_fixture_line() {
        let tmp = TempDir::new("read-fixture");
        let target = tmp.path().join("root.txt");
        fs::write(
            sidecar_path(&target),
            b"---arwe- 2024-07-18 10:00:00.20 root level file\n",
        )
        .unwrap();

        let meta = read_sidecar(&target).expect("should parse");
        assert_eq!(meta.prot, 0x11);
        assert_eq!(meta.comment.as_deref(), Some(&b"root level file"[..]));
    }

    /// Only the first line is read, and no more than a few KiB of the file: a
    /// huge sidecar neither fills the host's memory nor hides a good line.
    #[test]
    fn read_sidecar_reads_a_bounded_prefix_of_a_huge_file() {
        let tmp = TempDir::new("read-huge");
        let target = tmp.path().join("big.txt");
        let mut content = b"---arwe- 2024-07-18 10:00:00.20 first line\n".to_vec();
        content.resize(content.len() + 8 * 1024 * 1024, b'x');
        fs::write(sidecar_path(&target), content).unwrap();
        let meta = read_sidecar(&target).expect("the first line parses");
        assert_eq!(meta.comment.as_deref(), Some(&b"first line"[..]));
    }

    /// A sidecar that is a FIFO would block the host for ever on a read.
    #[test]
    #[cfg(unix)]
    fn read_sidecar_ignores_a_fifo() {
        let tmp = TempDir::new("read-fifo");
        let target = tmp.path().join("f.txt");
        let status = std::process::Command::new("mkfifo")
            .arg(sidecar_path(&target))
            .status()
            .expect("mkfifo");
        assert!(status.success());
        assert!(read_sidecar(&target).is_none(), "and it returns");
    }

    #[test]
    fn read_sidecar_missing_file_is_none() {
        let tmp = TempDir::new("read-missing");
        assert!(read_sidecar(&tmp.path().join("nope.txt")).is_none());
    }

    #[test]
    fn read_sidecar_corrupt_file_is_none() {
        let tmp = TempDir::new("read-corrupt");
        let target = tmp.path().join("f.txt");
        fs::write(sidecar_path(&target), b"not a valid uaem line\n").unwrap();
        assert!(read_sidecar(&target).is_none());
    }

    #[test]
    fn a_comment_with_latin1_bytes_round_trips_unchanged() {
        let tmp = TempDir::new("write-read-latin1");
        let target = tmp.path().join("f.txt");
        let meta = Meta {
            prot: 0,
            date: (1, 2, 3),
            comment: Some(b"caf\xE9 \xFF".to_vec()),
        };
        write_sidecar(&target, &meta).unwrap();
        assert_eq!(read_sidecar(&target).unwrap(), meta);
    }

    #[test]
    fn write_then_read_round_trips_with_a_comment() {
        let tmp = TempDir::new("write-read");
        let target = tmp.path().join("f.txt");
        let meta = Meta {
            prot: 0x05,
            date: (100, 90, 7),
            comment: Some(b"hello world".to_vec()),
        };
        write_sidecar(&target, &meta).unwrap();
        let read_back = read_sidecar(&target).expect("should parse what we just wrote");
        assert_eq!(read_back, meta);
    }

    #[test]
    fn write_then_read_round_trips_without_a_comment() {
        let tmp = TempDir::new("write-read-nocomment");
        let target = tmp.path().join("f.txt");
        let meta = Meta {
            prot: 0,
            date: (0, 0, 0),
            comment: None,
        };
        write_sidecar(&target, &meta).unwrap();
        let read_back = read_sidecar(&target).expect("should parse what we just wrote");
        assert_eq!(read_back, meta);
    }

    #[test]
    fn default_meta_matches_the_pre_existing_hardcoded_defaults() {
        let d = Meta::default();
        assert_eq!(d.prot, 0);
        assert_eq!(d.date, (0, 0, 0));
        assert_eq!(d.comment, None);
    }

    #[test]
    fn out_of_range_dates_do_not_make_the_sidecar_unreadable_362() {
        // A DateStamp with a minute of 6000 or a year past 9999 produced a
        // line the exact-length parser rejected, silently losing the
        // protection bits and comment with it.
        let tmp = TempDir::new("odd-dates");
        let target = tmp.path().join("f.txt");
        std::fs::write(&target, b"x").unwrap();
        for date in [
            (10, 6000, 0),
            (10, -5, 99_999),
            (4_000_000, 0, 0),
            (-3, 0, 0),
        ] {
            let meta = Meta {
                prot: 0x15,
                date,
                comment: Some(b"keep me".to_vec()),
            };
            write_sidecar(&target, &meta).unwrap();
            let back = read_sidecar(&target).expect("sidecar must still parse");
            assert_eq!(back.comment, Some(b"keep me".to_vec()), "{date:?}");
            assert_eq!(back.prot, 0x15, "{date:?}");
        }
    }
}
