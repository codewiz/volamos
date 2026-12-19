//! `WaitSelect` parks its task and lets the others run (issue #651), with `fixtures/selecttask`:
//! a child process (priority 4) waits in `WaitSelect` for a signal that only the main task
//! (priority 0) can send, then for a timeout while main sleeps. When `WaitSelect` polled
//! inside its handler, the child held the CPU for ever and main never ran.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn a_task_in_wait_select_does_not_starve_the_others() {
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020", "--net=loopback"])
        .arg(format!(
            "{}/../../fixtures/selecttask",
            env!("CARGO_MANIFEST_DIR")
        ))
        .stdin(Stdio::null())
        .output()
        .expect("failed to run volamos");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "child: waiting for a signal\n\
         main: ran while the child waits\n\
         child: woken by the signal\n\
         child: timed out after its whole timeout\n\
         child: Delay waited\n\
         main: lone timeout\n"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
}
