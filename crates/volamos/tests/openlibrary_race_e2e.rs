//! A second task opening a disk library while another task's open of it is still in the library's
//! init routine gets that load's base, not a second copy (issue #552). `fixtures/openrace` makes a
//! task and then opens `openrace.library` from the main task and from the new one;
//! `fixtures/openrace_lib` Delay()s inside its init, so the main task is switched out in the middle
//! of the load. Both exit 0 and print "openrace ok" when the two bases are the same, and exit 5
//! printing "two copies" when they are not.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

fn run(extra: &[&str]) -> std::process::Output {
    run_with("openrace_lib", extra)
}

fn run_with(library: &str, extra: &[&str]) -> std::process::Output {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    // One directory per run: the tests run in parallel.
    static RUN: AtomicU32 = AtomicU32::new(0);
    let libs = std::env::temp_dir().join(format!(
        "volamos-openrace-{}-{}",
        std::process::id(),
        RUN.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&libs).unwrap();
    std::fs::copy(fixtures.join(library), libs.join("openrace.library")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(extra)
        .arg("-V")
        .arg(format!("LIBS:{}", libs.display()))
        .arg(fixtures.join("openrace"))
        .output()
        .expect("failed to run volamos");
    let _ = std::fs::remove_dir_all(&libs);
    output
}

fn assert_one_copy(output: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "openrace ok\n",
        "stderr: {stderr}"
    );
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
}

#[test]
fn a_second_task_opening_a_library_mid_load_gets_the_same_base_552() {
    assert_one_copy(&run(&[]));
}

#[test]
fn the_same_under_the_sanitizer_and_the_jit_552() {
    assert_one_copy(&run(&["--sanitize"]));
    assert_one_copy(&run(&["--jit"]));
}

/// An init that refuses the load: the task that waited for it is woken, loads the library itself
/// and is refused too, where it would otherwise stay blocked and the main task's wait never end.
#[test]
fn a_waiting_task_is_woken_when_the_load_it_waited_for_is_refused_552() {
    let output = run_with("openrace_failinit_lib", &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "both refused\n",
        "stderr: {stderr}"
    );
    assert_eq!(output.status.code(), Some(6), "stderr: {stderr}");
}
