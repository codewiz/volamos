//! Buffer-taking calls given a size that cannot hold even the NUL write nothing (issue #655), and
//! `CreateIORequest` refuses a NULL port or a size under `sizeof(struct Message)`, with
//! `fixtures/smallbufs`. `GetCurrentDirName` with `i32::MIN` used to panic the host.

use std::process::Command;

#[test]
fn zero_size_buffers_are_left_alone_and_create_io_request_checks_its_arguments() {
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020"])
        .arg(format!(
            "{}/../../fixtures/smallbufs",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "NameFromLock size 0: failed, canary intact\n\
         GetCurrentDirName size 0: failed, canary intact\n\
         GetCurrentDirName size -2147483647-1: failed, canary intact\n\
         CreateIORequest size 4: NULL\n\
         CreateIORequest NULL port: NULL\n\
         CreateIORequest size 32: block\n"
    );
}
