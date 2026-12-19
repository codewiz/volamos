//! `OpenDevice` loads a device from `DEVS:` (issue #629), with `fixtures/testdev`
//! (a hand-written `RTF_AUTOINIT` `NT_DEVICE`) and `fixtures/devclient`, which checks
//! each step itself and prints one line per check.

use std::path::Path;
use std::process::Command;

/// A scratch directory that goes away with the test.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "volamos-disk-device-e2e-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_client(devs: &Path) -> (String, String, bool) {
    run_fixture(devs, "devclient")
}

fn run_fixture(devs: &Path, fixture: &str) -> (String, String, bool) {
    let fixtures = format!("{}/../../fixtures", env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg("-V")
        .arg(format!("DEVS:{}", devs.display()))
        .arg("--snoop")
        .arg(format!("{fixtures}/{fixture}"))
        .output()
        .expect("failed to run volamos");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

fn devs_with_testdev(dir: &Path) {
    let fixtures = format!("{}/../../fixtures", env!("CARGO_MANIFEST_DIR"));
    std::fs::copy(format!("{fixtures}/testdev"), dir.join("test.device")).unwrap();
}

/// Load, reopen, refuse a unit, close, expunge on the last close, load again, and a
/// device that is not there: every check in the client passes.
#[test]
fn a_device_loads_opens_closes_and_expunges() {
    let dir = Scratch::new("full");
    devs_with_testdev(&dir.0);
    let (stdout, stderr, ok) = run_client(&dir.0);
    assert!(ok, "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("FAILED"), "{stdout}");
    assert_eq!(stdout.matches(": ok").count(), 17, "{stdout}");
    assert!(
        stderr.contains("device \"test.device\" unit 0 -> opened (loaded from disk)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("device \"test.device\" closed and expunged"),
        "{stderr}"
    );
}

/// `DoIO`/`SendIO`/`WaitIO`/`CheckIO`/`AbortIO` on a loaded device run its own `BeginIO` and
/// `AbortIO` vectors: inline completion (no reply), a kept request replied later or aborted,
/// an unknown command, and a `DoIO` that blocks until another process releases it.
#[test]
fn io_to_a_loaded_device_runs_its_own_vectors() {
    let dir = Scratch::new("io");
    devs_with_testdev(&dir.0);
    let (stdout, stderr, ok) = run_fixture(&dir.0, "devio");
    assert!(ok, "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("FAILED"), "{stdout}");
    assert_eq!(stdout.matches(": ok").count(), 18, "{stdout}");
}

/// With nothing in `DEVS:`, even the first open fails, and the client reports it.
#[test]
fn a_device_missing_from_devs_fails_to_open() {
    let dir = Scratch::new("empty");
    let (stdout, _stderr, ok) = run_client(&dir.0);
    assert!(!ok);
    assert!(
        stdout.contains("open unit 0 (loads test.device): FAILED"),
        "{stdout}"
    );
}
