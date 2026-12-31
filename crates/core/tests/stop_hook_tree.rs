//! Windows-only lifecycle regression. All processes and files belong to this temporary fixture.
#![cfg(windows)]

use flint_core::{CheckCommand, NativeToolCancellationToken, ProcessCommandRunner, StopHookRunner};
use std::{
    env,
    error::Error,
    fs, io,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

type Test = Result<(), Box<dyn Error>>;
const OWNER: &str = "FLINT_TEST_JOB_OWNER";
const LIMIT: Duration = Duration::from_secs(2);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(800);

// The leader exits 0 as soon as it has spawned a descendant that retains its output pipes.
// Even an unmanaged child is finite, so a failing regression cannot leave a persistent process.
const SOURCE: &str = r#"
use std::{env, fs, os::windows::fs::OpenOptionsExt, process::Command, thread, time::Duration};
fn main() -> std::io::Result<()> {
    let mut args = env::args_os().skip(1);
    let marker = args.next().expect("lock path");
    if args.next().is_some() {
        let _lock = fs::File::options().write(true).create_new(true).share_mode(0).open(marker)?;
        thread::sleep(Duration::from_secs(5));
    } else {
        let _child = Command::new(env::current_exe()?).arg(marker).arg("leaf").spawn()?;
    }
    Ok(())
}
"#;

fn check(root: &Path) -> CheckCommand {
    CheckCommand::new(
        "tree",
        root.join("leader.exe").display().to_string(),
        vec![root.join("live").display().to_string()],
    )
}

fn wait_for_leaf(root: &Path, live: bool) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match fs::File::open(root.join("live")) {
            Err(err) if err.raw_os_error() == Some(32) && live => return Ok(()),
            Ok(_) if !live => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound && live => (),
            Err(err) if err.raw_os_error() == Some(32) => (),
            Err(err) => return Err(err),
            Ok(_) => return Err(io::Error::other("descendant exited before observation")),
        }
        if start.elapsed() > LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("descendant did not reach live={live}"),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn windows_checks_own_descendants_after_the_leader_exits() -> Test {
    if let Some(root) = env::var_os(OWNER) {
        ProcessCommandRunner.run(
            &check(Path::new(&root)),
            Duration::from_secs(10),
            &NativeToolCancellationToken::default(),
        )?;
        return Err("owner unexpectedly returned before it was terminated".into());
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("leader.rs"), SOURCE)?;
    let compiler = Command::new("rustup").args(["which", "rustc"]).output()?;
    assert!(compiler.status.success());
    let built = Command::new(String::from_utf8(compiler.stdout)?.trim())
        .current_dir(root)
        .args(["leader.rs", "-o", "leader.exe"])
        .status()?;
    assert!(built.success());

    let token = NativeToolCancellationToken::default();
    thread::scope(|s| -> Test {
        // A timeout during startup alone would not exercise descendant cleanup.
        let started = Instant::now();
        let observer = s.spawn(move || wait_for_leaf(root, true).map(|()| started.elapsed()));
        let result = ProcessCommandRunner.run(&check(root), COMMAND_TIMEOUT, &token)?;
        let elapsed = started.elapsed();
        assert!(
            result.timed_out && result.exit_code.is_none(),
            "leader exit incorrectly resolved tree: exit={:?} after {elapsed:?}",
            result.exit_code
        );
        assert!(elapsed < LIMIT, "deadline not enforced: {elapsed:?}");
        let locked = observer.join().expect("leaf observer").map_err(|err| {
            format!("no live descendant observed before timeout (runner took {elapsed:?}): {err}")
        })?;
        assert!(
            locked < COMMAND_TIMEOUT,
            "first descendant lock at {locked:?}, deadline {COMMAND_TIMEOUT:?}"
        );
        Ok(())
    })?;
    wait_for_leaf(root, false)?;
    fs::remove_file(root.join("live"))?;

    thread::scope(|s| -> Test {
        let signal = s.spawn(|| -> io::Result<()> {
            wait_for_leaf(root, true)?;
            token.cancel();
            Ok(())
        });
        let result = ProcessCommandRunner.run(&check(root), Duration::from_secs(8), &token)?;
        signal.join().expect("signalling thread")?;
        assert!(result.cancelled && result.exit_code.is_none());
        wait_for_leaf(root, false)?;
        Ok(())
    })?;
    fs::remove_file(root.join("live"))?;

    let mut owner = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "windows_checks_own_descendants_after_the_leader_exits",
        ])
        .env(OWNER, root)
        .spawn()?;
    let observed = wait_for_leaf(root, true);
    // Terminate only our owner; the OS must close the job and reap its surviving descendant.
    owner.kill()?;
    assert!(!owner.wait()?.success());
    observed?;
    wait_for_leaf(root, false)?;
    Ok(())
}
