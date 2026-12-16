#![cfg(target_os = "macos")]

use std::io::Write;
use std::process::{Command, Stdio};

const FLAG: &str = queryfolio_lib::exec_disclaimed::EXEC_DISCLAIMED_FLAG;

fn launcher() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_queryfolio"));
    command.arg(FLAG);
    command
}

#[test]
fn passes_stdout_stderr_and_the_exit_code_through() {
    // Arrange
    let mut command = launcher();
    command.args(["/bin/sh", "-c", "printf out; printf err >&2; exit 3"]);

    // Act
    let output = command.output().unwrap();

    // Assert
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"err");
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn passes_stdin_to_the_command() {
    // Arrange: config_override_write_command receives the YAML this way
    let mut command = launcher();
    command
        .arg("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());

    // Act
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"a: 1\n").unwrap();
    let output = child.wait_with_output().unwrap();

    // Assert
    assert_eq!(output.stdout, b"a: 1\n");
}

#[test]
fn replaces_the_launcher_so_the_caller_signals_the_command_itself() {
    // Arrange: the command reports its own pid
    let mut command = launcher();
    command
        .args(["/bin/sh", "-c", "echo $$"])
        .stdout(Stdio::piped());

    // Act
    let child = command.spawn().unwrap();
    let launcher_pid = child.id();
    let output = child.wait_with_output().unwrap();

    // Assert: same pid, so a timeout or kill-on-drop reaches the real command
    let reported: u32 = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(reported, launcher_pid);
}

#[test]
fn looks_the_program_up_on_path() {
    // Arrange
    let mut command = launcher();
    command.args(["sh", "-c", "printf found"]).env("PATH", "/usr/bin:/bin");

    // Act
    let output = command.output().unwrap();

    // Assert
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"found");
}

#[test]
fn restores_the_default_sigpipe_disposition() {
    // Arrange: with SIGPIPE still ignored, `yes` would get EPIPE and print an error
    let mut command = launcher();
    command.args(["/bin/sh", "-c", "yes | head -n 1"]);

    // Act
    let output = command.output().unwrap();

    // Assert
    assert_eq!(output.stdout, b"y\n");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[test]
fn reports_a_missing_command_with_exit_code_127() {
    // Arrange
    let mut command = launcher();
    command.arg("queryfolio-no-such-command");

    // Act
    let output = command.output().unwrap();

    // Assert
    assert_eq!(output.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("cannot run queryfolio-no-such-command"));
}
