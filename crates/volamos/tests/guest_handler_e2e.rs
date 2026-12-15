//! Packet I/O on a `FileHandle` the guest program is the DOS handler for
//! (issue #611), with `fixtures/guesthandler`: a program that makes a
//! `MsgPort` and a `FileHandle` of its own whose `fh_Type` is that port and
//! `fh_Arg1` is the address of its own `Input()` handle, starts a child process that calls `Write`, `Read`,
//! `FGetC`, `WaitForChar`, `SetMode` and `Close` on the handle, and answers the packets
//! those send with `ReplyPkt()`. Its output is the same on a real Kickstart
//! 3.1 (checked in Copperline on an A4000).

use std::process::Command;

fn volamos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
}

fn fixture() -> String {
    format!("{}/../../fixtures/guesthandler", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn a_guests_own_filehandle_gets_packets_for_read_write_waitforchar_setmode_and_close() {
    let output = volamos()
        .arg(fixture())
        .output()
        .expect("failed to run volamos");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout,
        "child: Write=5 Read=7 \"ABCDEFG\" FGetC=65 WaitForChar=-1 SetMode=-1 Close=-1\n\
         handler: 6 packets, wrote \"hello\", mode 1, stream ok=yes, sender ok=yes\n",
        "stderr: {stderr}"
    );
    assert!(output.status.success(), "stderr: {stderr}");
}

/// The handler being the task that asks can never be answered: reported as a
/// deadlock, not hung.
#[test]
fn a_handle_the_caller_is_itself_the_handler_for_is_a_reported_deadlock() {
    let output = volamos()
        .args([&fixture(), "self"])
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("would deadlock") && stderr.contains("handler"),
        "stderr: {stderr}"
    );
    assert!(!output.status.success());
}

/// A synchronous `SystemTagList` whose `SYS_Input`/`SYS_Output` are the
/// handle: the command runs as a process of the same run, writes its output
/// to the handler, and the caller gets its return code (issue #611).
#[test]
fn a_synchronous_system_call_gives_its_command_the_guest_handled_streams() {
    let dir = format!("{}/../../fixtures", env!("CARGO_MANIFEST_DIR"));
    let output = volamos()
        .args([
            "-V",
            &format!("WORK:{dir}"),
            "--cwd",
            "WORK:",
            fixture().as_str(),
            "system",
        ])
        .output()
        .expect("failed to run volamos");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stdout, "system: rc=7, handler logged \"emitted\n\"\n",
        "stderr: {stderr}"
    );
    assert!(output.status.success(), "stderr: {stderr}");
}
