//! End-to-end tests of `-D IMAGE,mount=NAME` (issue #461): a disk image's
//! filesystem as a DOS volume, driven through the `dirtest` and `filetest`
//! fixtures, which list `TEST:dir` and write then read back `TEST:out.txt`.
//!
//! `$HOME` and the working directory point at a temp directory, so no real
//! `~/.volamos` or `./.volamos` takes part.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use amiga_ffs::populate::Populator;
use amiga_ffs::{BlockSink, BlockSource, FormatOptions, Metadata, Variant, Volume};

const DIRTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/dirtest");
const FILETEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/filetest");
const SYSTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/systest");
const ECHOARGS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/echoargs");

/// volamos's own exit code for a run that failed before the guest ran.
const RUNTIME_ERROR: i32 = 98;

const BLOCKS: u64 = 1760;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "volamos-devvol-e2e-{tag}-{}-{n}",
            std::process::id()
        ));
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

struct Mem(Vec<u8>);

impl BlockSource for Mem {
    type Error = std::convert::Infallible;
    fn block_size(&self) -> usize {
        512
    }
    fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        let off = lba as usize * 512;
        buf.copy_from_slice(&self.0[off..off + 512]);
        Ok(())
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.0.len() as u64 / 512)
    }
}

impl BlockSink for Mem {
    type Error = std::convert::Infallible;
    fn block_size(&self) -> usize {
        512
    }
    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), Self::Error> {
        let off = lba as usize * 512;
        self.0[off..off + 512].copy_from_slice(buf);
        Ok(())
    }
    fn block_count(&self) -> Option<u64> {
        Some(self.0.len() as u64 / 512)
    }
}

/// An 880 KiB FFS floppy image, `Vol`, holding `dir/alpha.txt` and
/// `dir/beta.txt`.
fn make_adf(dir: &TempDir, name: &str) -> PathBuf {
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let mut pop = Populator::new(Mem(vec![0; BLOCKS as usize * 512]), &opts).unwrap();
    let root = pop.root_lba();
    let sub = pop.create_dir(root, b"dir", &Metadata::new()).unwrap();
    pop.create_file(sub, b"alpha.txt", &Metadata::new(), b"first")
        .unwrap();
    pop.create_file(sub, b"beta.txt", &Metadata::new(), b"second")
        .unwrap();
    let path = dir.path().join(name);
    fs::write(&path, pop.finish().unwrap().0).unwrap();
    path
}

fn run(dir: &TempDir, program: &str, disk: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["-D", disk])
        .arg(program)
        .output()
        .expect("failed to run the volamos binary")
}

/// The names the guest printed, sorted: a filesystem lists a directory in
/// the order of its hash table, as a real one does, not alphabetically.
fn listed(output: &Output) -> Vec<String> {
    let mut names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    names.sort();
    names
}

#[test]
fn the_guest_lists_a_directory_of_a_mounted_image() {
    let dir = TempDir::new("list");
    let image = make_adf(&dir, "vol.adf");
    let output = run(&dir, DIRTEST, &format!("{},mount=TEST", image.display()));
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(listed(&output), ["alpha.txt", "beta.txt"]);
}

#[test]
fn the_volume_name_is_matched_without_regard_to_case() {
    let dir = TempDir::new("case");
    let image = make_adf(&dir, "vol.adf");
    let output = run(&dir, DIRTEST, &format!("{},mount=test", image.display()));
    assert_eq!(listed(&output), ["alpha.txt", "beta.txt"]);
}

#[test]
fn a_file_the_guest_writes_is_in_the_image_afterwards() {
    let dir = TempDir::new("write");
    let image = make_adf(&dir, "vol.adf");
    let output = run(
        &dir,
        FILETEST,
        &format!("{},rw,mount=TEST", image.display()),
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!output.stdout.is_empty() && output.stdout != b"ERR\n");

    let mut vol = Volume::open(Mem(fs::read(&image).unwrap()), None).unwrap();
    let root = vol.root_lba();
    let entry = vol
        .lookup(root, b"out.txt")
        .unwrap()
        .expect("the file is on the disk");
    let chain = vol.file_chain(entry.lba).unwrap();
    let mut data = vec![0u8; chain.byte_size as usize];
    vol.read_range(&chain, 0, &mut data).unwrap();
    assert_eq!(
        data, output.stdout,
        "the guest read back what is on the disk"
    );
}

#[test]
fn an_image_not_opened_rw_is_not_written() {
    let dir = TempDir::new("ro");
    let image = make_adf(&dir, "vol.adf");
    let before = fs::read(&image).unwrap();
    let output = run(&dir, FILETEST, &format!("{},mount=TEST", image.display()));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"ERR\n");
    assert_eq!(fs::read(&image).unwrap(), before);
}

#[test]
fn an_image_with_no_filesystem_cannot_be_mounted() {
    let dir = TempDir::new("blank");
    let image = dir.path().join("blank.hdf");
    fs::write(&image, vec![0u8; 512 * 64]).unwrap();
    let output = run(&dir, DIRTEST, &format!("{},mount=TEST", image.display()));
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("can't mount it as TEST"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn part_without_mount_is_refused() {
    let dir = TempDir::new("part");
    let image = make_adf(&dir, "vol.adf");
    let output = run(&dir, DIRTEST, &format!("{},part=DH0", image.display()));
    assert_ne!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("part= needs mount="));
}

#[test]
fn mounting_under_the_name_of_a_host_volume_is_refused() {
    let dir = TempDir::new("clash");
    let image = make_adf(&dir, "vol.adf");
    // SYS: is there by default, and C: is an assign on it.
    for name in ["SYS", "c"] {
        let output = run(&dir, DIRTEST, &format!("{},mount={name}", image.display()));
        assert_eq!(output.status.code(), Some(RUNTIME_ERROR), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("already a volume or assign"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn mounting_a_removable_unit_is_refused() {
    let dir = TempDir::new("removable");
    let image = make_adf(&dir, "vol.adf");
    let output = run(
        &dir,
        DIRTEST,
        &format!("{},removable,mount=TEST", image.display()),
    );
    assert_ne!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("can't be used with removable"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn mountall_on_a_disk_with_no_partition_table_is_an_error_that_says_so() {
    let dir = TempDir::new("mountall-adf");
    let image = make_adf(&dir, "vol.adf");
    let output = run(&dir, DIRTEST, &format!("{},mountall", image.display()));
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("needs a disk with a partition table") && stderr.contains("vol.adf"),
        "{stderr}"
    );
}

#[test]
fn mountall_cannot_be_combined_with_a_name() {
    let dir = TempDir::new("mountall-name");
    let image = make_adf(&dir, "vol.adf");
    let output = run(
        &dir,
        DIRTEST,
        &format!("{},mountall,mount=TEST", image.display()),
    );
    assert_ne!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("mountall"));
}

/// An 880 KiB FFS floppy image with the `echoargs` fixture program in its root.
fn make_adf_with_echoargs(dir: &TempDir, name: &str) -> PathBuf {
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let mut pop = Populator::new(Mem(vec![0; BLOCKS as usize * 512]), &opts).unwrap();
    let root = pop.root_lba();
    pop.create_file(
        root,
        b"echoargs",
        &Metadata::new(),
        &fs::read(ECHOARGS).unwrap(),
    )
    .unwrap();
    let path = dir.path().join(name);
    fs::write(&path, pop.finish().unwrap().0).unwrap();
    path
}

#[test]
fn system_runs_a_program_that_is_stored_on_a_mounted_image() {
    let dir = TempDir::new("system");
    let image = make_adf_with_echoargs(&dir, "progs.adf");
    // systest runs "TEST:echoargs sys arg" with System(), prints what that
    // printed, then "after system", and exits 42 if the command returned 0.
    let output = run(&dir, SYSTEST, &format!("{},mount=TEST", image.display()));
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let nested = stdout.find("sys arg \n").expect("the nested program ran");
    let after = stdout.find("after system\n").expect("the caller went on");
    assert!(nested < after, "{stdout:?}");
}

#[test]
fn system_of_a_program_that_is_not_on_the_image_fails_cleanly() {
    let dir = TempDir::new("system-missing");
    let image = make_adf(&dir, "vol.adf"); // no echoargs on it
    let output = run(&dir, SYSTEST, &format!("{},mount=TEST", image.display()));
    assert_eq!(output.status.code(), Some(99), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("after system"));
}

#[test]
fn system_finds_a_program_through_an_assign_onto_a_mounted_image() {
    let dir = TempDir::new("assign");
    let image = make_adf_with_echoargs(&dir, "progs.adf");
    // systest runs "TEST:echoargs": TEST: is an assign onto DH0:, which is
    // the image, so the program comes off the disk through the assign.
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["-D", &format!("{},mount=DH0", image.display())])
        .args(["-a", "TEST:DH0:"])
        .arg(SYSTEST)
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("sys arg \n"), "{stdout:?}");
}

/// A minimal overlay executable (`HUNK_OVERLAY`): a root node whose first
/// hunk is the 24-byte `OverlayHeader` the loader fills in, a jump over it,
/// and code that exits 0 only if the loader patched `oh_FileHandle` (a flat
/// load leaves it 0, so exits 5); and one overlay node that is never asked for.
fn overlay_program() -> Vec<u8> {
    let mut buf = Vec::new();
    let mut put = |v: u32| buf.extend_from_slice(&v.to_be_bytes());
    put(0x3F3); // HUNK_HEADER
    put(0);
    put(2); // the whole tree: the root's hunk and the node's
    put(0);
    put(0);
    put(10); // hunk 0: 10 longwords
    put(0x3E9); // HUNK_CODE
    put(10);
    put(0x6000_0016); // oh_Jump: bra.w over the header (to offset 24)
    put(0x0000_ABCD); // oh_Magic
    put(0); // oh_FileHandle (the loader's)
    put(0); // oh_OVTab
    put(0); // oh_Segments
    put(0); // oh_GV
    put(0x203A_FFEE); // move.l -18(pc),d0   (oh_FileHandle)
    put(0x4A80_6704); // tst.l d0 ; beq.s +4
    put(0x7000_4E75); // moveq #0,d0 ; rts
    put(0x7005_4E75); // moveq #5,d0 ; rts
    put(0x3F2); // HUNK_END
    put(0x3F5); // HUNK_OVERLAY
    put(0);
    put(1);
    put(0x3F3); // the node
    put(0);
    put(2);
    put(1);
    put(1);
    put(1);
    put(0x3E9);
    put(1);
    put(0x7000_4E75);
    put(0x3F2);
    put(0x3F6); // HUNK_BREAK
    buf
}

#[test]
fn system_runs_an_overlay_executable_stored_on_a_mounted_image() {
    let dir = TempDir::new("overlay-image");
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let mut pop = Populator::new(Mem(vec![0; BLOCKS as usize * 512]), &opts).unwrap();
    let root = pop.root_lba();
    pop.create_file(root, b"echoargs", &Metadata::new(), &overlay_program())
        .unwrap();
    let image = dir.path().join("ovl.adf");
    fs::write(&image, pop.finish().unwrap().0).unwrap();
    // systest exits 42 if System() of TEST:echoargs returned 0, 99 if the
    // command could not be run.
    let output = run(&dir, SYSTEST, &format!("{},mount=TEST", image.display()));
    assert_eq!(output.status.code(), Some(42), "{output:?}");
}

#[test]
fn system_runs_an_overlay_executable_stored_on_a_host_volume() {
    let dir = TempDir::new("overlay-host");
    let progs = dir.path().join("progs");
    fs::create_dir(&progs).unwrap();
    fs::write(progs.join("echoargs"), overlay_program()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["-V", &format!("TEST:{}", progs.display())])
        .arg(SYSTEST)
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(42), "{output:?}");
}

/// The `systest` fixture with its command `TEST:echoargs sys arg` changed to
/// the bare `echoargs sys arg` (padded with NULs to the same length, so
/// nothing after it moves).
fn systest_with_a_bare_command(dir: &TempDir) -> PathBuf {
    let mut bytes = fs::read(SYSTEST).unwrap();
    let old = b"TEST:echoargs sys arg";
    let at = bytes
        .windows(old.len())
        .position(|w| w == old)
        .expect("systest holds its command line");
    let new = b"echoargs sys arg";
    bytes[at..at + new.len()].copy_from_slice(new);
    bytes[at + new.len()..at + old.len()].fill(0);
    let path = dir.path().join("systest-bare");
    fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn a_bare_command_is_found_in_the_command_path_on_an_image() {
    let dir = TempDir::new("path-image");
    let image = make_adf_with_echoargs(&dir, "progs.adf");
    let program = systest_with_a_bare_command(&dir);
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_volamos"))
            .env("HOME", dir.path())
            .current_dir(dir.path())
            .args(["-D", &format!("{},mount=TEST", image.display())])
            .args(extra)
            .arg(&program)
            .output()
            .expect("failed to run the volamos binary")
    };
    // Not in the current directory or in C:, so not found...
    assert_eq!(run(&[]).status.code(), Some(99));
    // ...until the image's root is on the command path.
    let output = run(&["--path", "TEST:"]);
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("sys arg \n"));
}

#[test]
fn path_in_a_config_file_adds_command_directories_on_the_host_too() {
    let dir = TempDir::new("path-config");
    let progs = dir.path().join("progs");
    fs::create_dir(&progs).unwrap();
    fs::copy(ECHOARGS, progs.join("echoargs")).unwrap();
    let program = systest_with_a_bare_command(&dir);
    fs::write(
        dir.path().join(".volamos"),
        format!("VOLUME=TOOLS:{}\nPATH=TOOLS:\n", progs.display()),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .arg(&program)
        .output()
        .expect("failed to run the volamos binary");
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("sys arg \n"));
}

#[test]
fn a_path_directory_that_cannot_be_locked_is_a_warning_not_an_error() {
    let dir = TempDir::new("path-missing");
    let program = systest_with_a_bare_command(&dir);
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["--path", "NOWHERE:bin"])
        .arg(&program)
        .output()
        .expect("failed to run the volamos binary");
    // The command isn't anywhere, but the run was not refused.
    assert_eq!(output.status.code(), Some(99), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("can't lock NOWHERE:bin"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `systest` with its command `TEST:echoargs sys arg` changed to `command`
/// (shorter than 21 bytes; padded with NULs).
fn systest_running(dir: &TempDir, name: &str, command: &str) -> PathBuf {
    let mut bytes = fs::read(SYSTEST).unwrap();
    let old = b"TEST:echoargs sys arg";
    let at = bytes
        .windows(old.len())
        .position(|w| w == old)
        .expect("systest holds its command line");
    assert!(command.len() < old.len());
    bytes[at..at + command.len()].copy_from_slice(command.as_bytes());
    bytes[at + command.len()..at + old.len()].fill(0);
    let path = dir.path().join(name);
    fs::write(&path, bytes).unwrap();
    path
}

/// A floppy image holding `files` (name, contents) in its root.
fn make_adf_with(dir: &TempDir, name: &str, files: &[(&str, Vec<u8>)]) -> PathBuf {
    let opts = FormatOptions::new(Variant::Ffs, BLOCKS, b"Vol");
    let mut pop = Populator::new(Mem(vec![0; BLOCKS as usize * 512]), &opts).unwrap();
    let root = pop.root_lba();
    for (file, contents) in files {
        pop.create_file(root, file.as_bytes(), &Metadata::new(), contents)
            .unwrap();
    }
    let path = dir.path().join(name);
    fs::write(&path, pop.finish().unwrap().0).unwrap();
    path
}

#[test]
fn a_command_started_by_system_can_start_commands_of_its_own() {
    // The program runs TEST:inner, which is `systest` itself and runs
    // TEST:echoargs: two levels, as `smake` runs `sc`, which runs `slink`.
    let dir = TempDir::new("nested-system");
    let image = make_adf_with(
        &dir,
        "progs.adf",
        &[
            ("inner", fs::read(SYSTEST).unwrap()),
            ("echoargs", fs::read(ECHOARGS).unwrap()),
        ],
    );
    let program = systest_running(&dir, "outer", "TEST:inner sys arg");
    let output = run(
        &dir,
        program.to_str().unwrap(),
        &format!("{},mount=TEST", image.display()),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // echoargs printed its arguments (so the inner System() ran it), and the
    // inner systest then reported it was done.
    assert!(stdout.contains("sys arg \n"), "{stdout:?}\n{output:?}");
    assert!(stdout.contains("after system\n"), "{stdout:?}");
}

#[test]
fn a_program_that_runs_itself_ends_in_a_failed_system_not_a_crash() {
    let dir = TempDir::new("nested-recursion");
    let program = systest_running(&dir, "again", "TEST:again");
    let image = make_adf_with(&dir, "loop.adf", &[("again", fs::read(&program).unwrap())]);
    let output = run(
        &dir,
        program.to_str().unwrap(),
        &format!("{},mount=TEST", image.display()),
    );
    // Every level's System() returned non-zero, so each systest exited 99.
    assert_eq!(output.status.code(), Some(99), "{output:?}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("panicked"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
