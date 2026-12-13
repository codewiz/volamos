//! Phase L3 end-to-end test: drives the actual `volamos` binary (same
//! pattern as `dosseg_e2e.rs`/`runcmdtest_e2e.rs`) against
//! `fixtures/libcall`, proving `OpenLibrary` genuinely loads a real
//! disk-based `RTF_AUTOINIT` library end to end at the CLI level -- not
//! just via `volamos-core`'s in-process tests
//! (`crates/volamos-core/src/execlib.rs`'s `loaded_library_e2e` module) --
//! covering both name-resolution paths (bare name via `LIBS:`, and a
//! full path) that `OpenLibrary`'s real resolution logic tells apart.
//! See `fixtures/libcall.s`'s header comment for the exact program flow.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const LIBCALL_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/libcall");
const TESTLIB_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/testlib");

/// `fixtures/libcall`'s success output -- see `fixtures/libcall.s`'s
/// header comment for what each line proves.
const EXPECTED_STDOUT: &str = "user ok\nadd ok\ncnt ok\n";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = env::temp_dir().join(format!("volamos-libcall-e2e-{tag}-{pid}-{n}"));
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

fn volamos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
}

fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout should be valid UTF-8")
}

/// Sets up a temp dir with `libs/test.library` (a copy of
/// `fixtures/testlib`) and a `Vfs` mapping `SYS:` to it and `LIBS:` to
/// `SYS:libs` -- the same shape `execlib.rs`'s own `vfs_with_libs_file`
/// test helper uses, but via the real CLI's `-V`/`-a` flags (see
/// `phase2_e2e.rs`'s `dirtest_resolves_a_simple_assign` for that flag
/// pattern).
fn setup_libs_dir(tag: &str) -> TempDir {
    let tmp = TempDir::new(tag);
    fs::create_dir(tmp.path().join("libs")).expect("create libs dir");
    fs::copy(TESTLIB_PATH, tmp.path().join("libs").join("test.library"))
        .expect("copy testlib fixture");
    tmp
}

/// Test A: bare-name open ("test.library"), resolved via the `LIBS:`
/// assign.
#[test]
fn opens_library_by_bare_name_via_libs_assign() {
    let tmp = setup_libs_dir("bare-name");

    let output = volamos()
        .arg("-V")
        .arg(format!("SYS:{}", tmp.path().display()))
        .arg("-a")
        .arg("LIBS:SYS:libs")
        .arg(LIBCALL_PATH)
        .arg("test.library")
        .output()
        .expect("failed to run volamos");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout_of(&output), EXPECTED_STDOUT);
}

/// Test B: the same fixture, same library, but opened via a full path
/// ("SYS:libs/test.library") instead of a bare name -- exercises
/// `OpenLibrary`'s other name-resolution branch with the same binary.
#[test]
fn opens_library_by_full_path() {
    let tmp = setup_libs_dir("full-path");

    let output = volamos()
        .arg("-V")
        .arg(format!("SYS:{}", tmp.path().display()))
        .arg("-a")
        .arg("LIBS:SYS:libs")
        .arg(LIBCALL_PATH)
        .arg("SYS:libs/test.library")
        .output()
        .expect("failed to run volamos");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout_of(&output), EXPECTED_STDOUT);
}

/// Test C: no library file present at all -- `OpenLibrary("test.library",
/// 0)` returns NULL, so `libcall` takes its documented failure branch.
#[test]
fn missing_library_prints_open_failed_and_exits_ten() {
    let tmp = TempDir::new("missing-lib");
    fs::create_dir(tmp.path().join("libs")).expect("create empty libs dir");

    let output = volamos()
        .arg("-V")
        .arg(format!("SYS:{}", tmp.path().display()))
        .arg("-a")
        .arg("LIBS:SYS:libs")
        .arg(LIBCALL_PATH)
        .arg("test.library")
        .output()
        .expect("failed to run volamos");

    assert_eq!(
        output.status.code(),
        Some(10),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout_of(&output), "open failed\n");
}

/// A temp dir with `Deep/test.library` only: no `LIBS:` has it.
fn setup_deep_dir(tag: &str) -> TempDir {
    let tmp = TempDir::new(tag);
    fs::create_dir(tmp.path().join("Deep")).expect("create Deep");
    fs::copy(TESTLIB_PATH, tmp.path().join("Deep").join("test.library"))
        .expect("copy testlib fixture");
    tmp
}

fn open_from(tmp: &TempDir, cwd: &str, name: &str) -> std::process::Output {
    volamos()
        .arg("-V")
        .arg(format!("SYS:{}", tmp.path().display()))
        .arg("--cwd")
        .arg(cwd)
        .arg(LIBCALL_PATH)
        .arg(name)
        .output()
        .expect("failed to run volamos")
}

/// A real Kickstart 3.1 (40.68) and 3.2 open a library given as a path
/// relative to the current directory, and a bare name that is in it
/// (Copperline, with the library only in `TEST:Deep`): `Deep/x` from
/// `TEST:`, and `x` from `TEST:Deep`. A door game that keeps its libraries
/// in `Libs/` next to itself (Grotte, `OpenLibrary("Libs/topazterm.library")`)
/// depends on it.
#[test]
fn opens_a_library_by_a_path_relative_to_the_current_directory() {
    let tmp = setup_deep_dir("cwd-path");
    let output = open_from(&tmp, "SYS:", "Deep/test.library");
    assert_eq!(
        stdout_of(&output),
        EXPECTED_STDOUT,
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn opens_a_bare_library_name_that_is_in_the_current_directory() {
    let tmp = setup_deep_dir("cwd-bare");
    let output = open_from(&tmp, "SYS:Deep", "test.library");
    assert_eq!(
        stdout_of(&output),
        EXPECTED_STDOUT,
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// And where the library isn't, it still fails, as on Kickstart: the bare
/// name from `TEST:` (the library is in `TEST:Deep`) is `NULL` there.
#[test]
fn a_library_that_is_not_in_the_current_directory_or_libs_still_fails() {
    let tmp = setup_deep_dir("cwd-miss");
    let output = open_from(&tmp, "SYS:", "test.library");
    assert_eq!(stdout_of(&output), "open failed\n");
}

/// And a relative path is looked for under `SYS:` too: on Kickstart 3.1 and
/// 3.2 `Deep/x` opens from `RAM:`, which has no `Deep`, when it is in the
/// boot volume's.
#[test]
fn opens_a_library_by_a_path_relative_to_the_root_of_sys_from_another_volume() {
    let tmp = setup_deep_dir("sys-root");
    let other = TempDir::new("sys-root-other");
    let output = volamos()
        .arg("-V")
        .arg(format!("SYS:{}", tmp.path().display()))
        .arg("-V")
        .arg(format!("OTHER:{}", other.path().display()))
        .arg("--cwd")
        .arg("OTHER:")
        .arg(LIBCALL_PATH)
        .arg("Deep/test.library")
        .output()
        .expect("failed to run volamos");
    assert_eq!(
        stdout_of(&output),
        EXPECTED_STDOUT,
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A name that goes to the current directory's parent: `/Deep/x` opens from
/// `TEST:Deep` on Kickstart 3.1 and 3.2 (its parent has `Deep`). (From the
/// root of a volume it fails there, where this runtime's file system takes
/// the parent of a root to be the root: a difference of the file system's,
/// not of library lookup, and not covered here.)
#[test]
fn a_parent_relative_library_name_opens_from_the_current_directorys_parent() {
    let tmp = setup_deep_dir("parent");
    let from_deep = open_from(&tmp, "SYS:Deep", "/Deep/test.library");
    assert_eq!(stdout_of(&from_deep), EXPECTED_STDOUT);
}

/// What is looked at first: `LIBS:`, then the current directory, then the
/// root of `SYS:`. A file that is not a library in a place that comes later
/// would make the open fail if it were taken, so success shows it wasn't.
#[test]
fn libs_comes_before_the_current_directory_and_the_current_directory_before_sys() {
    // `LIBS:` over the current directory: a good one in `libs/`, rubbish in
    // the directory the program is in.
    let tmp = setup_libs_dir("precedence-libs");
    fs::create_dir(tmp.path().join("Deep")).expect("create Deep");
    fs::write(
        tmp.path().join("Deep").join("test.library"),
        b"not a library",
    )
    .expect("write rubbish");
    let output = volamos()
        .arg("-V")
        .arg(format!("SYS:{}", tmp.path().display()))
        .arg("-a")
        .arg("LIBS:SYS:libs")
        .arg("--cwd")
        .arg("SYS:Deep")
        .arg(LIBCALL_PATH)
        .arg("test.library")
        .output()
        .expect("failed to run volamos");
    assert_eq!(stdout_of(&output), EXPECTED_STDOUT, "LIBS: first");

    // The current directory over `SYS:`: the good one is `SYS:Deep/`, and
    // there is rubbish at `SYS:Deep/Deep/`.
    let tmp = setup_deep_dir("precedence-cwd");
    fs::create_dir_all(tmp.path().join("Deep").join("Deep")).expect("create Deep/Deep");
    fs::write(
        tmp.path().join("Deep").join("Deep").join("test.library"),
        b"not a library",
    )
    .expect("write rubbish");
    // From `SYS:Deep`, `Deep/test.library` is the rubbish in the current
    // directory, and the good one is under `SYS:`: taking the current
    // directory's first, the open fails, as it does on a real Kickstart's
    // (which finds a library there only if it is one).
    let from_deep = open_from(&tmp, "SYS:Deep", "Deep/test.library");
    assert_ne!(
        stdout_of(&from_deep),
        EXPECTED_STDOUT,
        "the current directory comes before SYS:"
    );
}
