//! Binary-level smoke tests: the CLI must parse --help without launching
//! the TUI or touching the network/filesystem.

use std::process::Command;

#[test]
fn help_exits_zero_and_mentions_cwd() {
    let out = Command::new(env!("CARGO_BIN_EXE_prloom"))
        .arg("--help")
        .output()
        .expect("run prloom --help");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("prloom"),
        "help text missing program name:\n{text}"
    );
    assert!(text.contains("--cwd"), "help text missing --cwd:\n{text}");
}

#[test]
fn unknown_flag_fails() {
    let out = Command::new(env!("CARGO_BIN_EXE_prloom"))
        .arg("--definitely-not-a-flag")
        .output()
        .expect("run prloom with bad flag");
    assert!(!out.status.success());
}
