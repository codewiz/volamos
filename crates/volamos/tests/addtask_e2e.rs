//! Issue #461 end-to-end tests: `exec.library`'s `AddTask`/`RemTask` as
//! amiga.lib's `CreateTask()` uses them, through the actual `volamos`
//! binary (same `CARGO_BIN_EXE_volamos` convention as `phase3_e2e.rs`)
//! running `fixtures/addtask` (`fixtures/addtask.s`): a task made with
//! `AllocEntry` + `AddTask(task, entry, NULL)` really runs and `Signal`s
//! its creator, returning from its entry reaches exec's default
//! finaliser, and `RemTask` of a task parked in `Wait(0)` removes it.
//! The unit tests in `crates/volamos-core/src/exectask.rs` cover each
//! step in isolation; this proves the whole `CreateTask` idiom end to
//! end, including under `--sanitize`, whose tracked stack region has to
//! follow a switch onto the task's `AllocEntry`'d stack.

use std::process::Command;

const ADDTASK_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/addtask");

fn volamos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
}

fn assert_addtask_ok(output: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "addtask should exit 0 (every checked step passing); stderr: {stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "addtask ok\n",
        "addtask's success path PutStrs exactly this message; stderr: {stderr}"
    );
}

#[test]
fn create_task_style_tasks_run_signal_their_creator_and_are_removed_461() {
    let output = volamos()
        .arg(ADDTASK_PATH)
        .output()
        .expect("failed to run volamos");
    assert_addtask_ok(&output);
}

#[test]
fn create_task_style_tasks_run_clean_under_the_sanitizer_461() {
    let output = volamos()
        .arg("--sanitize")
        .arg(ADDTASK_PATH)
        .output()
        .expect("failed to run volamos");
    assert_addtask_ok(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("sanitize"),
        "no sanitizer finding is expected from a CreateTask task running on its own stack: {stderr}"
    );
}
