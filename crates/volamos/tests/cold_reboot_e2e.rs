//! `ColdReboot` ends the run, as a reset ends everything on a real machine: the program prints
//! "before", calls it, and what follows (`moveq #5,d0`) never runs. The exit status is 0, one line
//! on stderr says why, and `--report-json` has `outcome.reason` `cold_reboot`.

use std::process::{Command, Output};

fn program() -> Vec<u8> {
    let mut code: Vec<u16> = vec![
        0x41FA, 0x0014, // lea msg(pc),a0
        0x2208, // move.l a0,d1
        0x4EAE, 0xFC4C, // jsr -948(a6): PutStr (A6 is dos.library at entry)
        0x2C78, 0x0004, // movea.l 4.w,a6
        0x4EAE, 0xFD2A, // jsr -726(a6): ColdReboot
        0x7005, // moveq #5,d0: never reached
        0x4E75, // rts
    ];
    code.extend([0x6265, 0x666F, 0x7265, 0x0A00]); // "before\n\0"
    code.push(0x4E71); // pads the hunk to a longword
    let mut out = Vec::new();
    let mut push = |w: u32| out.extend_from_slice(&w.to_be_bytes());
    for w in [
        0x3F3,
        0,
        1,
        0,
        0,
        (code.len() / 2) as u32,
        0x3E9,
        (code.len() / 2) as u32,
    ] {
        push(w);
    }
    for pair in code.chunks(2) {
        push((u32::from(pair[0]) << 16) | u32::from(pair[1]));
    }
    push(0x3F2);
    out
}

fn run(tag: &str, flags: &[&str]) -> (Output, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("volamos-coldreboot-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let prog = dir.join("prog");
    std::fs::write(&prog, program()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(flags)
        .arg(&prog)
        .output()
        .expect("failed to run volamos");
    (output, dir)
}

#[test]
fn cold_reboot_ends_the_run_with_status_zero_and_a_note() {
    let (output, dir) = run("plain", &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "before\n");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("volamos: ColdReboot called, stopping as a reset would"),
        "{output:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_report_says_the_run_ended_in_a_cold_reboot() {
    let dir =
        std::env::temp_dir().join(format!("volamos-coldreboot-{}-report", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.json");
    let prog = dir.join("prog");
    std::fs::write(&prog, program()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg("--report-json")
        .arg(&report)
        .arg(&prog)
        .output()
        .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = std::fs::read_to_string(&report).unwrap();
    assert!(text.contains("\"reason\": \"cold_reboot\""), "{text}");
    assert!(text.contains("\"exit_code\": 0"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// From a second task, while the main task waits for ever: the whole run ends.
#[test]
fn a_cold_reboot_from_another_task_ends_the_whole_run() {
    for flags in [&[][..], &["--sanitize"][..], &["--jit"][..]] {
        let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
            .args(flags)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/coldreboot_task"
            ))
            .output()
            .expect("failed to run volamos");
        assert_eq!(output.status.code(), Some(0), "{flags:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "",
            "{flags:?}: the main task never woke"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ColdReboot called"),
            "{flags:?}: {output:?}"
        );
    }
}
