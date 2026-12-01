//! Issue #461 end-to-end tests: exec's device I/O (`crates/volamos-core/
//! src/execio.rs`) against `timer.device`, through the actual `volamos`
//! binary running `fixtures/iotest` (`fixtures/iotest.s`). Each step of
//! the fixture exits with its own code, listed in its header: a `SendIO`
//! that completes at once is replied to its port, `DoIO` and an amiga.lib
//! `BeginIO` with `IOF_QUICK` complete without a message, `BeginIO`
//! through `io_Device`-30 works quick and not, `CheckIO` before and after
//! completion, `AbortIO` of a pending request (exec's and the `-36`
//! vector) and of a completed one, requests in flight from two tasks at
//! once, and a `Delay` after a `WaitIO` that slept.

use std::process::Command;

const IOTEST_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/iotest");

fn volamos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
}

fn assert_iotest_ok(output: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "iotest should exit 0; any other code is the step that failed (see \
         fixtures/iotest.s); stderr: {stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "iotest ok\n",
        "iotest's success path PutStrs exactly this message; stderr: {stderr}"
    );
}

#[test]
fn device_io_follows_exec_quick_and_reply_rules_on_timer_device_461() {
    let output = volamos()
        .arg(IOTEST_PATH)
        .output()
        .expect("failed to run volamos");
    assert_iotest_ok(&output);
}

#[test]
fn device_io_follows_exec_rules_without_the_jit_461() {
    let output = volamos()
        .args(["--no-jit", IOTEST_PATH])
        .output()
        .expect("failed to run volamos");
    assert_iotest_ok(&output);
}

#[test]
fn device_io_runs_clean_under_the_sanitizer_461() {
    let output = volamos()
        .args(["--sanitize", IOTEST_PATH])
        .output()
        .expect("failed to run volamos");
    assert_iotest_ok(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("sanitize"),
        "no sanitizer finding is expected: {stderr}"
    );
}
