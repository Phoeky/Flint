#![cfg(any(windows, unix))]

use std::{io, process::Command};

fn run(mode: &str) -> io::Result<String> {
    let result = Command::new(env!("CARGO_BIN_EXE_pty_flood"))
        .arg(mode)
        .output()?;
    assert!(result.status.success(), "{mode}: {result:?}");
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

#[test]
fn observer_detach_keeps_real_console_alive_and_terminal_text_cannot_report_success()
-> io::Result<()> {
    assert!(run("probe")?.contains("exit=Exited(7)"));
    Ok(())
}

#[test]
fn cancel_stops_the_whole_job() -> io::Result<()> {
    let output = run("cancel")?;
    assert!(output.contains("exit=Cancelled"));
    assert!(output.contains("descendant-pid="));
    Ok(())
}

#[test]
fn deadline_stops_the_whole_job() -> io::Result<()> {
    let output = run("timeout")?;
    assert!(output.contains("exit=TimedOut"));
    assert!(output.contains("descendant-pid="));
    Ok(())
}

#[test]
fn unknown_commands_and_extra_arguments_are_rejected() -> io::Result<()> {
    for args in [vec!["unknown"], vec!["probe", "unexpected"]] {
        let result = Command::new(env!("CARGO_BIN_EXE_pty_flood"))
            .args(args)
            .output()?;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
    Ok(())
}
