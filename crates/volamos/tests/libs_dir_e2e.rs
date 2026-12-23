//! `--libs-dir` pointed at a directory with a `dos.library` in it, as the
//! `Libs:` of an AmigaOS 3.2 installation can be (issue #707). Drives the
//! actual `volamos` binary; `fixtures/testlib` stands in for the real file.

use std::process::Command;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

/// volamos keeps its own `dos.library` and says so, once, whatever the case
/// of the file's name.
#[test]
fn a_dos_library_in_libs_dir_is_left_alone_with_a_warning_707() {
    for name in ["dos.library", "DOS.library"] {
        let dir = std::env::temp_dir().join(format!("volamos-707-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(format!("{FIXTURES}/testlib"), dir.join(name)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
            .arg("--libs-dir")
            .arg(&dir)
            .arg(format!("{FIXTURES}/consoletask"))
            .output()
            .expect("failed to run volamos");
        std::fs::remove_dir_all(&dir).unwrap();
        let plain = Command::new(env!("CARGO_BIN_EXE_volamos"))
            .arg(format!("{FIXTURES}/consoletask"))
            .output()
            .expect("failed to run volamos");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), plain.status.code(), "{stderr}");
        assert_eq!(output.stdout, plain.stdout, "{stderr}");
        assert_eq!(stderr.matches("warning: --libs-dir").count(), 1, "{stderr}");
        assert!(stderr.contains(name), "{stderr}");
    }
}
