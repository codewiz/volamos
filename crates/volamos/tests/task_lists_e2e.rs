//! `ExecBase->TaskReady`/`TaskWait` hold the tasks, and `FindTask("name")` finds them
//! (issue #629: ARI's server finds out whether a client still exists by walking them),
//! with `fixtures/taskwalk`. Its output is the same on a real Kickstart 3.1
//! (checked in Copperline on an A4000).

use std::process::Command;

#[test]
fn tasks_are_on_taskready_or_taskwait_with_the_matching_state_until_they_end() {
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg(format!(
            "{}/../../fixtures/taskwalk",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        "this task: running, state 2\n\
         sleeper: TaskWait, state 4\n\
         spinner: TaskReady, state 3\n\
         after they end: sleeper gone, spinner gone\n",
        "stderr: {stderr}"
    );
    assert!(output.status.success(), "stderr: {stderr}");
}
