//! End-to-end tests of `-D`/`--disk` and the `DISK=` config key (issue
//! #461): a real `volamos` run of `fixtures/scsitest`, which opens
//! `scsi.device`, reads block 1 of the image and writes it to block 2.
//!
//! `$HOME` and the working directory point at a temp directory, so no
//! real `~/.volamos` or `./.volamos` takes part.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const SCSITEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/scsitest");

/// volamos's own exit code for a run that failed before the guest ran.
const RUNTIME_ERROR: i32 = 98;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("volamos-disk-e2e-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// An 8-block image whose block `n` is filled with `n`, except that block
/// 1 starts with "VOLA".
fn make_image(dir: &TempDir, name: &str) -> PathBuf {
    let mut data = Vec::new();
    for block in 0..8u8 {
        data.extend_from_slice(&[block; 512]);
    }
    data[512..516].copy_from_slice(b"VOLA");
    let path = dir.path().join(name);
    fs::write(&path, data).unwrap();
    path
}

fn volamos(dir: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(args)
        .output()
        .expect("failed to run the volamos binary")
}

fn block(image: &Path, n: usize) -> Vec<u8> {
    fs::read(image).unwrap()[n * 512..(n + 1) * 512].to_vec()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_read_write_image_is_read_and_written_through_scsi_device() {
    let dir = TempDir::new("rw");
    let image = make_image(&dir, "disk.hdf");
    let spec = format!("{},rw", image.display());
    let output = volamos(&dir, &["-D", &spec, SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        block(&image, 2),
        block(&image, 1),
        "block 1 was copied to 2"
    );
    assert_eq!(&block(&image, 2)[..4], b"VOLA");
}

#[test]
fn an_image_is_read_only_unless_rw_is_given() {
    let dir = TempDir::new("ro");
    let image = make_image(&dir, "disk.hdf");
    let output = volamos(&dir, &["-D", image.to_str().unwrap(), SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(28), "TDERR_WriteProt");
    assert_eq!(block(&image, 2), vec![2u8; 512], "block 2 is untouched");
}

#[test]
fn opening_a_unit_with_no_image_fails_as_a_controller_with_nothing_on_it() {
    let dir = TempDir::new("nounit");
    let output = volamos(&dir, &[SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(32), "TDERR_BadUnitNum");
    let image = make_image(&dir, "disk.hdf");
    let output = volamos(&dir, &["-D", image.to_str().unwrap(), SCSITEST, "1"]);
    assert_eq!(output.status.code(), Some(32), "only unit 0 has an image");
}

#[test]
fn unit_n_gives_the_image_that_unit_number() {
    let dir = TempDir::new("unit");
    let image = make_image(&dir, "disk.hdf");
    let spec = format!("{},rw,unit=3", image.display());
    let output = volamos(&dir, &["-D", &spec, SCSITEST, "3"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let output = volamos(&dir, &["-D", &spec, SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(32), "unit 0 has no image");
}

#[test]
fn a_missing_image_is_an_error_before_the_guest_runs() {
    let dir = TempDir::new("missing");
    let output = volamos(&dir, &["-D", "nope.hdf", SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR));
    assert!(
        stderr(&output).contains("can't open disk image nope.hdf"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_bad_disk_option_is_a_usage_error() {
    let dir = TempDir::new("badopt");
    let output = volamos(&dir, &["-D", "disk.hdf,wibble", SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(2), "a clap usage error");
    assert!(stderr(&output).contains("wibble"), "{}", stderr(&output));
}

#[test]
fn the_disk_config_key_gives_the_same_unit_with_its_path_next_to_the_file() {
    let dir = TempDir::new("config");
    let image = make_image(&dir, "disk.hdf");
    fs::write(dir.path().join(".volamos"), "DISK=disk.hdf,rw\n").unwrap();
    let output = volamos(&dir, &[SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(&block(&image, 2)[..4], b"VOLA");
}

#[test]
fn the_same_image_named_twice_is_one_image_not_a_lock_fight() {
    let dir = TempDir::new("twice");
    let image = make_image(&dir, "disk.hdf");
    let spec = image.to_str().unwrap();
    let output = volamos(&dir, &["-D", spec, "-D", spec, SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR));
    assert!(
        stderr(&output).contains("already attached as scsi.device unit 0"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_named_unit_is_taken_before_images_are_numbered_in_order() {
    let dir = TempDir::new("order");
    let a = make_image(&dir, "a.hdf");
    let b = make_image(&dir, "b.hdf");
    // `a` has no unit of its own and comes first, but `b` asked for unit 0.
    let b_spec = format!("{},rw,unit=0", b.display());
    let output = volamos(
        &dir,
        &["-D", a.to_str().unwrap(), "-D", &b_spec, SCSITEST, "0"],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(&block(&b, 2)[..4], b"VOLA", "unit 0 is b, written");
    assert_eq!(block(&a, 2), vec![2u8; 512], "a, read-only, is unit 1");
}

const REMOVABLETEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/removabletest");
const TDEJECT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/tdeject");
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

#[test]
fn a_removable_unit_ejects_and_inserts_causing_its_change_interrupts() {
    let dir = TempDir::new("removable");
    let image = make_image(&dir, "disk.hdf");
    let spec = format!("{},rw,removable", image.display());
    // `removabletest` leaves a change interrupt, ejects (the interrupt
    // runs, a read fails with TDERR_DiskChanged), inserts (it runs again),
    // removes the interrupt and ejects once more (it doesn't run).
    let output = volamos(&dir, &["-D", &spec, REMOVABLETEST]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn a_command_run_by_execute_ejects_the_disk_the_parent_is_using() {
    let dir = TempDir::new("nested-eject");
    let image = make_image(&dir, "disk.hdf");
    let spec = format!("{},rw,removable", image.display());
    let test_volume = format!("TEST:{FIXTURES}");
    // The same program, but each eject and insert is `Execute("TEST:tdeject
    // scsi.device 0")`, a nested run with its own memory: the disk and its
    // media state are shared, and the parent's interrupt runs at its next
    // request on the unit.
    let output = volamos(&dir, &["-D", &spec, "-V", &test_volume, REMOVABLETEST, "x"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn a_fixed_unit_cannot_be_ejected() {
    let dir = TempDir::new("fixed-eject");
    let image = make_image(&dir, "disk.hdf");
    let spec = format!("{},rw", image.display());
    // Step 2, the eject, fails.
    let output = volamos(&dir, &["-D", &spec, REMOVABLETEST]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    // tdeject itself reports TD_EJECT's TDERR_NotSpecified.
    let output = volamos(&dir, &["-D", &spec, TDEJECT, "scsi.device", "0"]);
    assert_eq!(output.status.code(), Some(20), "{}", stderr(&output));
}

#[test]
fn tdeject_toggles_a_removable_unit_and_needs_an_argument() {
    let dir = TempDir::new("tdeject");
    let image = make_image(&dir, "disk.hdf");
    let spec = format!("{},removable", image.display());
    let output = volamos(&dir, &["-D", &spec, TDEJECT, "scsi.device", "0"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let output = volamos(&dir, &["-D", &spec, TDEJECT]);
    assert_eq!(output.status.code(), Some(5), "no unit given");
}

/// `make_image`'s image, gzip-compressed.
fn make_gzip_image(dir: &TempDir, name: &str) -> PathBuf {
    use std::io::Write as _;
    let raw = make_image(dir, "raw.hdf");
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&fs::read(raw).unwrap()).unwrap();
    let path = dir.path().join(name);
    fs::write(&path, enc.finish().unwrap()).unwrap();
    path
}

#[test]
fn a_gzip_image_is_read_by_the_guest_and_is_read_only() {
    let dir = TempDir::new("gzip");
    let image = make_gzip_image(&dir, "disk.hdz");
    // scsitest reads block 1 and writes it to block 2: the read is of the
    // decompressed disk, and the write finds it protected.
    let output = volamos(&dir, &["-D", &image.display().to_string(), SCSITEST, "0"]);
    assert_eq!(
        output.status.code(),
        Some(28),
        "TDERR_WriteProt: {}",
        stderr(&output)
    );
}

#[test]
fn a_gzip_image_cannot_be_opened_with_rw() {
    let dir = TempDir::new("gzip-rw");
    let image = make_gzip_image(&dir, "disk.adz");
    let spec = format!("{},rw", image.display());
    let output = volamos(&dir, &["-D", &spec, SCSITEST, "0"]);
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR));
    assert!(
        stderr(&output).contains("gzip-compressed"),
        "{}",
        stderr(&output)
    );
}
