//! Regression coverage for cli#39: stdout writes must exit quietly on
//! `ErrorKind::BrokenPipe` instead of panicking.

use std::process::{Command, Stdio};

/// `clap_complete::generate` unwraps write errors, so `tastile completions
/// bash | head` panicked on EPIPE. Closing the read end before the child
/// writes makes the first write fail deterministically.
#[test]
fn completions_exit_cleanly_when_stdout_is_a_broken_pipe() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tastile"))
        .args(["completions", "bash"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tastile completions");

    // Drop the read end immediately: every subsequent stdout write fails
    // with EPIPE / ERROR_BROKEN_PIPE.
    drop(child.stdout.take().expect("stdout is piped"));

    let output = child.wait_with_output().expect("wait for tastile");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected clean exit, got {:?}; stderr: {stderr}",
        output.status
    );
    assert!(
        !stderr.contains("panicked"),
        "unexpected panic on broken pipe; stderr: {stderr}"
    );
}
