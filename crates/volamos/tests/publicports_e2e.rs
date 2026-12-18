//! `AddPort`/`FindPort`/`RemPort` on the public port list, with
//! `fixtures/publicports` (built with m68k-amigaos-gcc; its output is the same on a
//! real Kickstart 3.1, checked in Copperline on an A4000): priority order, the first of
//! two ports of one name, case-sensitive names, a message sent to a port found by name,
//! a lookup from another process, and `RemPort`.

use std::process::Command;

#[test]
fn a_public_port_is_found_by_name_until_it_is_removed() {
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg(format!(
            "{}/../../fixtures/publicports",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        "before AddPort: none\n\
         ports.test: high\n\
         ports.other: other\n\
         Ports.Test: none\n\
         message delivered: yes\n\
         another process finds: high\n\
         after RemPort(high): low\n\
         after RemPort(low): none\n\
         ports.other after RemPort: none\n",
        "stderr: {stderr}"
    );
    assert!(output.status.success(), "stderr: {stderr}");
}
