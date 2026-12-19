//! `--sanitize` names the image of a PC in a program `LoadSeg` loaded (issue #648), not only
//! the main program's: `fixtures/sysredir` starts `fixtures/memtest overrun` as a process of
//! the same run (its output redirected, which keeps it in-process), and the heap overrun is
//! in `memtest`.

use std::process::{Command, Stdio};

fn run(extra: &[&str]) -> String {
    let fixtures = format!("{}/../../fixtures", env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--sanitize", "--cpu", "68020", "-V"])
        .arg(format!("FIX:{fixtures}"))
        .args(["--path", "FIX:"])
        .args(extra)
        .arg(format!("{fixtures}/sysredir"))
        .args(["sync", "memtest overrun >NIL:"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run volamos");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_violation_in_a_child_names_the_child() {
    let stderr = run(&[]);
    assert!(
        stderr.contains("invalid 1-byte write") && stderr.contains("heap redzone"),
        "{stderr}"
    );
    assert!(
        stderr.contains("memtest hunk 0+0x"),
        "the child's image (its host path, ending in memtest) and offset: {stderr}"
    );
}

#[test]
fn the_json_report_names_it_too() {
    let dir = std::env::temp_dir().join(format!("volamos-sanitize-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.json");
    run(&["--report-json", report.to_str().unwrap()]);
    let json = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(json.contains("memtest hunk 0+0x"), "{json}");
}
