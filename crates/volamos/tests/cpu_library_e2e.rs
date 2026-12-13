//! `--cpu-library`: a real library opened before the program runs, as
//! `SetPatch` does at boot. Drives the actual `volamos` binary with the
//! repo's own `testlib` fixtures standing in for a real
//! `68040.library`/`68060.library` (the mechanism is the same: guest code
//! opened by a prologue, then the program starts); the real libraries are
//! checked by hand, see `userdocs/CLI-Reference.md`.

use std::process::Command;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

fn volamos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
}

fn fixture(name: &str) -> String {
    format!("{FIXTURES}/{name}")
}

/// `fixtures/libcall` opens the library it is given and calls it. Opened by
/// the prologue first, the library is there for the program's own open by
/// the same path; its last check (the open count is exactly 1) then sees
/// the extra open and says `bad`, which is how this shows the open came
/// before the program ran.
#[test]
fn the_library_is_opened_before_the_program_starts() {
    let with = volamos()
        .args(["--cpu-library", &fixture("testlib"), &fixture("libcall")])
        .arg("CPULIB:testlib")
        .output()
        .expect("failed to run volamos");
    let stdout = String::from_utf8_lossy(&with.stdout);
    assert!(
        stdout.starts_with("user ok\nadd ok\n"),
        "stdout: {stdout}, stderr: {}",
        String::from_utf8_lossy(&with.stderr)
    );
    assert_eq!(
        stdout, "user ok\nadd ok\nbad\n",
        "open count 2: opened before"
    );

    // Without the flag there is no such volume or library.
    let without = volamos()
        .args([&fixture("libcall"), "CPULIB:testlib"])
        .output()
        .expect("failed to run volamos");
    assert_eq!(String::from_utf8_lossy(&without.stdout), "open failed\n");
}

/// `--snoop` names every library open: the prologue's own, before the
/// program runs, is the first thing it logs. This is the direct evidence
/// that the library is opened first, whatever the program then does.
#[test]
fn the_prologues_open_is_the_first_thing_snoop_sees() {
    let output = volamos()
        .args([
            "-s",
            "--cpu-library",
            &fixture("testlib"),
            &fixture("hello"),
        ])
        .output()
        .expect("failed to run volamos");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first = stderr
        .lines()
        .find(|l| l.starts_with("snoop: library"))
        .unwrap_or_default();
    assert!(
        first.contains("CPULIB:testlib"),
        "the first library open logged should be the prologue's: {stderr}"
    );
}

/// A library whose init refuses stops the run with exit 98 and a message
/// that says why, and the program is never started.
#[test]
fn a_library_that_will_not_open_ends_the_run_before_the_program() {
    let output = volamos()
        .args([
            "--cpu-library",
            &fixture("testlib_initfail"),
            &fixture("hello"),
        ])
        .output()
        .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(98), "volamos's own failure code");
    assert!(
        output.stdout.is_empty(),
        "the program must not run: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--cpu-library") && stderr.contains("OpenLibrary failed"),
        "stderr: {stderr}"
    );
}

/// A file `LoadSeg` can't load (here an assembly source) gets no stand-in
/// library: the open fails and the run stops before the program, as for a
/// library whose init refuses.
#[test]
fn a_file_that_does_not_load_ends_the_run_before_the_program() {
    let output = volamos()
        .args(["--cpu-library", &fixture("echoargs.s"), &fixture("hello")])
        .output()
        .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(98), "volamos's own failure code");
    assert!(
        output.stdout.is_empty(),
        "the program must not run: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LoadSeg failed") && stderr.contains("OpenLibrary failed"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("fake library"), "stderr: {stderr}");
}

/// `testlib` opens but, unlike a real 68040/68060 library, never sets
/// `AFF_68881 | AFF_68882`: on a 68040 the run warns that programs saw no
/// FPU. On the default 68000 there is no `AFF_FPU40`, and nothing to warn
/// about.
#[test]
fn a_library_that_leaves_the_fpu_flags_clear_is_warned_about() {
    let on_68040 = volamos()
        .args([
            "--cpu",
            "68040",
            "--cpu-library",
            &fixture("testlib"),
            &fixture("hello"),
        ])
        .output()
        .expect("failed to run volamos");
    assert!(
        on_68040.status.success(),
        "a warning, not a failure: {}",
        String::from_utf8_lossy(&on_68040.stderr)
    );
    let stderr = String::from_utf8_lossy(&on_68040.stderr);
    assert!(
        stderr.contains("left AFF_68881 and AFF_68882 clear"),
        "stderr: {stderr}"
    );

    let on_68000 = volamos()
        .args(["--cpu-library", &fixture("testlib"), &fixture("hello")])
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&on_68000.stderr);
    assert!(!stderr.contains("AFF_68881"), "stderr: {stderr}");
}

#[test]
fn a_missing_library_file_is_one_clear_error() {
    let output = volamos()
        .args([
            "--cpu-library",
            "/nonexistent/68060.library",
            &fixture("hello"),
        ])
        .output()
        .expect("failed to run volamos");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("not a file"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn it_cannot_be_combined_with_fpsp_emulate() {
    let output = volamos()
        .args([
            "--fpsp",
            "--cpu-library",
            &fixture("testlib"),
            &fixture("hello"),
        ])
        .output()
        .expect("failed to run volamos");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot be used with"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
