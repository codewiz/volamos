//! Runs the bash script `volamos --completions bash` prints, in a real
//! bash, against command lines split the way bash splits them (issue
//! #457). bash breaks completion words at `:` as well as whitespace, so
//! `-V SYS:/x` arrives as `-V SYS : /x`; the wrapper has to find
//! `<program>` regardless. Skipped where there is no `bash` on `PATH`.

use std::process::Command;

/// Sources the script, then completes each line in `cases`, printing
/// `<count> <first candidate>` per line.
const HARNESS: &str = r#"
source "$1"; shift
for line in "$@"; do
    COMP_LINE="$line"; COMP_POINT=${#COMP_LINE}
    spaced="${COMP_LINE//:/ : }"; read -ra COMP_WORDS <<< "$spaced"
    [[ "$COMP_LINE" =~ [[:space:]]$ ]] && COMP_WORDS+=("")
    COMP_CWORD=$((${#COMP_WORDS[@]} - 1)); COMPREPLY=()
    _volamos_args volamos "${COMP_WORDS[$COMP_CWORD]}" "${COMP_WORDS[$COMP_CWORD-1]}"
    echo "${#COMPREPLY[@]} ${COMPREPLY[0]}"
done
"#;

fn complete(lines: &[&str]) -> Option<Vec<String>> {
    let script = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--completions", "bash"])
        .output()
        .expect("failed to run the volamos binary");
    assert!(script.status.success());
    let path =
        std::env::temp_dir().join(format!("volamos-completions-{}.bash", std::process::id()));
    std::fs::write(&path, &script.stdout).unwrap();
    let output = Command::new("bash")
        .arg("-c")
        .arg(HARNESS)
        .arg("harness")
        .arg(&path)
        .args(lines)
        .output();
    let _ = std::fs::remove_file(&path);
    let output = output.ok()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect(),
    )
}

#[test]
fn bash_offers_flags_only_before_program() {
    let cases = [
        ("volamos --no-c", "1 --no-config"),
        ("volamos -V SYS:/x --no-c", "1 --no-config"),
        ("volamos --gdbserver localhost:1234 --no-c", "1 --no-config"),
        ("volamos -vV SYS:/x --no-c", "1 --no-config"),
        ("volamos -VWORK:/data --no-c", "1 --no-config"),
        ("volamos -VWORK:/data prog --no-c", "0 "),
        ("volamos -V SYS:/x prog --no-c", "0 "),
        ("volamos -- prog --no-c", "0 "),
    ];
    let lines: Vec<&str> = cases.iter().map(|(line, _)| *line).collect();
    let Some(got) = complete(&lines) else {
        eprintln!("no bash on PATH; skipping");
        return;
    };
    for ((line, want), got) in cases.iter().zip(&got) {
        assert_eq!(got, want, "completing {line:?}");
    }
    assert_eq!(got.len(), cases.len());
}
