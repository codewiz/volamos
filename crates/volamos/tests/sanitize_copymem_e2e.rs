//! `--sanitize` reports a `CopyMem` that runs past the end of its destination block (issue
//! #655), with `fixtures/copyoverrun`: it copies 16 bytes into an 8-byte `AllocMem` block.

use std::process::Command;

#[test]
fn a_copymem_overflow_is_an_invalid_write_into_the_redzone() {
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg("--sanitize")
        .arg(format!(
            "{}/../../fixtures/copyoverrun",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("sanitizer: 1 site(s), 1 violation(s)")
            && stderr.contains("invalid 1-byte write")
            && stderr.contains("(heap redzone)"),
        "{stderr}"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "copied\n");
}
