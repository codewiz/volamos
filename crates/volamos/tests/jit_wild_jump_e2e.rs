//! A jump to unmapped memory stops at once under `--jit` (issue #655), with `fixtures/wildjump`.
//! The JIT batch used to be unbounded, so the guest ran roughly a billion zero words and then
//! stopped at a bogus "unhandled library call" in low memory.

use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn a_wild_jump_under_jit_reports_the_program_counter_leaving_guest_memory() {
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020", "--jit"])
        .arg(format!(
            "{}/../../fixtures/wildjump",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("program counter ran off the end of guest memory"),
        "{stderr}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "took {:?}",
        started.elapsed()
    );
}
