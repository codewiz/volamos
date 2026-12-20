//! A child process that gives itself a name the runtime does not own (`ln_Name = "static"`)
//! exits cleanly (issue #655), with `fixtures/renamechild`. The exit path used to free that
//! pointer as its own heap block and panic the host.

use std::process::Command;

#[test]
fn a_child_that_renames_itself_exits_without_panicking_the_host() {
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020"])
        .arg(format!(
            "{}/../../fixtures/renamechild",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "done\n");
}
