use flint_core::{
    CheckCommand, HookLimits, HookOutcome, NativeToolCancellationToken, OperationClass,
    SandboxCheck, StopHookRunContext, StopHookRunIdentity,
};
use flint_daemon::{ExecutionError, run_headless};
use flint_protocol::TaskState;
use flint_storage::{History, StopHookCheckState, StopHookRunState};
use std::{
    env,
    error::Error,
    fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

type Test = Result<(), Box<dyn Error>>;
fn id() -> StopHookRunIdentity {
    StopHookRunIdentity {
        run_id: "run".into(),
        session_id: "session".into(),
        task_id: "task".into(),
        turn_id: "turn".into(),
    }
}
fn context(token: &NativeToolCancellationToken) -> StopHookRunContext<'_> {
    StopHookRunContext {
        cancellation: token,
        estimated_cost_micros: None,
        repair_attempt: 0,
        repeated_error_count: 0,
    }
}
fn approved_fixture(command: CheckCommand) -> SandboxCheck {
    SandboxCheck::new(command, OperationClass::ReadOnly).approve_external_program_once()
}
fn check(name: &str, exit: i32) -> SandboxCheck {
    #[cfg(windows)]
    let (program, args) = (
        env::var("ComSpec").expect("Windows command processor"),
        vec![
            "/D".into(),
            "/C".into(),
            format!("if exist source.txt (exit /B {exit}) else (exit /B 98)"),
        ],
    );
    #[cfg(not(windows))]
    let (program, args) = (
        "/bin/sh".to_owned(),
        vec![
            "-c".into(),
            format!("test -f source.txt || exit 98; exit {exit}"),
        ],
    );
    approved_fixture(CheckCommand::new(name, program, args))
}
fn slow_check() -> CheckCommand {
    #[cfg(windows)]
    let (program, args) = (
        format!(
            r"{}\System32\PING.EXE",
            env::var("SystemRoot").expect("Windows root")
        ),
        vec!["127.0.0.1".into(), "-n".into(), "6".into()],
    );
    #[cfg(not(windows))]
    let (program, args) = ("/bin/sleep".to_owned(), vec!["5".into()]);
    CheckCommand::new("slow", program, args)
}
fn recover(store: &Path) -> Result<std::process::Output, std::io::Error> {
    Command::new(env!("CARGO_BIN_EXE_flint-daemon"))
        .arg("recover")
        .arg(store)
        .output()
}

#[test]
fn only_the_complete_preset_passes_and_reopening_never_repeats_it() -> Test {
    for (code, expected) in [(0, TaskState::Completed), (7, TaskState::Failed)] {
        let work = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        fs::write(work.path().join("source.txt"), "fixture")?;
        let result = run_headless(store.path(), |host| {
            let task = host.start_sandbox_task(
                work.path(),
                id(),
                vec![check("compile", 0), check("test", code), check("lint", 0)],
                HookLimits::default(),
            )?;
            task.request_completion(context(&NativeToolCancellationToken::default()))
        })?;
        assert_eq!(result.state, expected);
        let history = History::read_only(store.path())?;
        assert_eq!(history.execution_state("run")?, Some(expected));
        let run = history.stop_hook_run("run")?.ok_or("missing run")?;
        assert_eq!(run.checks[0].exit_code, Some(0));
        assert_eq!(run.checks[1].exit_code, Some(code));
        if code == 0 {
            assert!(matches!(result.evidence, HookOutcome::Passed { .. }));
            assert!(
                run.checks
                    .iter()
                    .all(|c| c.state == StopHookCheckState::Passed)
            );
        } else {
            assert!(
                matches!(result.evidence,HookOutcome::FailedCheck { result } if result.check_id == "test")
            );
            assert_eq!(run.checks[2].state, StopHookCheckState::Pending);
        }
        run_headless(store.path(), |host| {
            assert_eq!(host.interrupted_runs(), 0);
            assert!(
                host.start_sandbox_task(
                    work.path(),
                    id(),
                    vec![check("other", 0)],
                    HookLimits::default()
                )
                .is_err()
            );
            Ok(())
        })?;
        assert_eq!(history.stop_hook_run("run")?, Some(run));
    }
    Ok(())
}

#[test]
fn real_timeout_cancellation_budget_and_missing_executable_never_pass() -> Test {
    for (name, run_state, task_state) in [
        ("timeout", StopHookRunState::TimedOut, TaskState::Failed),
        ("total", StopHookRunState::TimedOut, TaskState::Failed),
        ("cancel", StopHookRunState::Cancelled, TaskState::Cancelled),
        (
            "budget",
            StopHookRunState::BudgetExceeded,
            TaskState::BudgetExceeded,
        ),
        ("missing", StopHookRunState::Failed, TaskState::Failed),
    ] {
        let work = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        let mut limits = HookLimits::default();
        let token = NativeToolCancellationToken::default();
        let mut cmd = slow_check();
        match name {
            "timeout" => limits.per_command = Duration::from_millis(100),
            "total" => limits.total = Duration::from_millis(100),
            "cancel" => token.cancel(),
            "budget" => limits.max_cost_micros = Some(10),
            "missing" => cmd.program = work.path().join("missing.exe").display().to_string(),
            _ => unreachable!(),
        }
        let outcome = run_headless(store.path(), |host| {
            host.start_sandbox_task(
                work.path(),
                id(),
                vec![approved_fixture(cmd), check("must-not-run", 0)],
                limits,
            )?
            .request_completion(context(&token))
        })?;
        assert_eq!(outcome.state, task_state);
        let history = History::read_only(store.path())?;
        assert_eq!(history.execution_state("run")?, Some(task_state));
        let run = history.stop_hook_run("run")?.ok_or("missing run")?;
        assert_eq!(run.state, run_state);
        assert_eq!(run.checks[1].state, StopHookCheckState::Pending);
        if matches!(name, "cancel" | "budget") {
            assert_eq!(run.checks[0].state, StopHookCheckState::Pending);
        }
    }
    Ok(())
}

#[test]
fn terminal_sql_failure_rolls_back_success_and_restart_requires_reconciliation() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    fs::write(work.path().join("source.txt"), "fixture")?;
    let result = run_headless(store.path(), |host| {
        let task = host.start_sandbox_task(
            work.path(),
            id(),
            vec![check("compile", 0)],
            HookLimits::default(),
        )?;
        let db = rusqlite::Connection::open(store.path().join("history.sqlite3"))
            .expect("open fault connection");
        db.execute_batch(
            "CREATE TRIGGER fail_terminal BEFORE UPDATE ON task_executions
            WHEN NEW.state='completed' BEGIN SELECT RAISE(ABORT,'injected terminal failure'); END;",
        )
        .expect("inject failure");
        task.request_completion(context(&NativeToolCancellationToken::default()))
    });
    assert!(
        result
            .expect_err("must propagate commit error")
            .to_string()
            .contains("injected terminal failure")
    );
    let history = History::read_only(store.path())?;
    let run = history
        .stop_hook_run("run")?
        .ok_or("missing interrupted run")?;
    assert_eq!(run.checks[0].state, StopHookCheckState::Passed);
    assert_eq!(run.state, StopHookRunState::Running);
    assert_eq!(history.execution_state("run")?, Some(TaskState::Verifying));
    assert!(recover(store.path())?.status.success());
    assert_eq!(history.execution_state("run")?, Some(TaskState::Recovering));
    assert_eq!(
        history.stop_hook_run("run")?.ok_or("lost run")?.state,
        StopHookRunState::Interrupted
    );
    Ok(())
}

#[test]
fn forced_restart_never_replays_a_running_check() -> Test {
    // Launch the real worker in a separate process with a fixed, local test preset. No
    // production command-line switches for arbitrary commands or simulated failures.
    if let Some(root) = env::var_os("FLINT_RESTART_TEST_ROOT") {
        let root = Path::new(&root);
        run_headless(&root.join("store"), |host| {
            host.start_sandbox_task(
                &root.join("work"),
                id(),
                vec![
                    check("first", 0),
                    approved_fixture(slow_check()),
                    check("last", 0),
                ],
                HookLimits::default(),
            )?
            .request_completion(context(&NativeToolCancellationToken::default()))?;
            Ok(())
        })?;
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let store = temp.path().join("store");
    fs::create_dir(temp.path().join("work"))?;
    fs::write(temp.path().join("work/source.txt"), "fixture")?;
    let mut child = Command::new(env::current_exe()?)
        .args(["--exact", "forced_restart_never_replays_a_running_check"])
        .env("FLINT_RESTART_TEST_ROOT", temp.path())
        .spawn()?;
    let start = Instant::now();
    let history = loop {
        if let Ok(db) = History::read_only(&store)
            && let Some(run) = db.stop_hook_run("run")?
            && run.checks[1].state == StopHookCheckState::Running
        {
            break db;
        }
        if child.try_wait()?.is_some() {
            return Err("worker exited before second check".into());
        }
        if start.elapsed() > Duration::from_secs(10) {
            child.kill()?;
            child.wait()?;
            return Err("worker did not enter verification".into());
        }
        thread::sleep(Duration::from_millis(10));
    };
    let busy = recover(&store)?;
    assert!(!busy.status.success());
    assert!(String::from_utf8_lossy(&busy.stderr).contains("Busy"));
    assert!(matches!(
        run_headless(&store, |_| Ok(())),
        Err(ExecutionError::Busy)
    ));
    assert_eq!(history.execution_state("run")?, Some(TaskState::Verifying));
    // Crash the worker itself. Killing the verifier first lets the still-live
    // worker persist a failed check before the crash. On Windows the verifier
    // belongs to the worker's kill-on-close Job.
    child.kill()?;
    assert!(!child.wait()?.success());
    let first = recover(&store)?;
    assert!(first.status.success());
    assert_eq!(String::from_utf8(first.stdout)?.trim(), "interrupted=1");
    assert_eq!(history.execution_state("run")?, Some(TaskState::Recovering));
    let run = history.stop_hook_run("run")?.ok_or("lost run")?;
    assert_eq!(run.state, StopHookRunState::Interrupted);
    assert_eq!(run.checks[0].state, StopHookCheckState::Passed);
    assert_eq!(run.checks[1].state, StopHookCheckState::Interrupted);
    assert_eq!(run.checks[2].state, StopHookCheckState::Pending);
    let second = recover(&store)?;
    assert!(second.status.success());
    assert_eq!(String::from_utf8(second.stdout)?.trim(), "interrupted=0");
    assert_eq!(history.stop_hook_run("run")?, Some(run));
    Ok(())
}

#[test]
fn real_rust_compile_and_test_failures_block_pseudo_completion() -> Test {
    let work = tempfile::tempdir()?;
    let compiler = Command::new("rustup").args(["which", "rustc"]).output()?;
    assert!(compiler.status.success());
    let compiler = String::from_utf8(compiler.stdout)?;
    let compiler = compiler.trim();
    let suite = work
        .path()
        .join(format!("suite{}", env::consts::EXE_SUFFIX));
    fs::write(
        work.path().join("broken.rs"),
        "fn main() { let _: u8 = false; }",
    )?;
    fs::write(
        work.path().join("suite.rs"),
        r#"#[test] fn deliberately_failing() { panic!("fixture assertion"); }"#,
    )?;
    let build = Command::new(compiler)
        .current_dir(work.path())
        .args(["--test", "suite.rs", "-o"])
        .arg(&suite)
        .output()?;
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    for (check, diagnostic) in [
        (
            CheckCommand::new(
                "compile",
                compiler,
                vec!["--emit=metadata".into(), "broken.rs".into()],
            ),
            "E0308",
        ),
        (
            CheckCommand::new("test", suite.display().to_string(), vec![]),
            "fixture assertion",
        ),
    ] {
        let store = tempfile::tempdir()?;
        let verification = run_headless(store.path(), |host| {
            host.start_sandbox_task(
                work.path(),
                id(),
                vec![approved_fixture(check)],
                HookLimits::default(),
            )?
            .request_completion(context(&NativeToolCancellationToken::default()))
        })?;
        assert_eq!(verification.state, TaskState::Failed);
        let run = History::read_only(store.path())?
            .stop_hook_run("run")?
            .ok_or("missing run")?;
        assert_eq!(run.state, StopHookRunState::Failed);
        assert!(run.checks[0].exit_code.is_some_and(|code| code != 0));
        assert!(
            run.checks[0]
                .summary
                .as_deref()
                .is_some_and(|s| s.contains(diagnostic)),
            "{:?}",
            run.checks[0].summary
        );
    }
    Ok(())
}

#[test]
fn replacing_workspace_after_admission_blocks_even_an_identical_check() -> Test {
    let root = tempfile::tempdir()?;
    let work = root.path().join("work");
    let store = root.path().join("store");
    fs::create_dir(&work)?;
    fs::write(work.join("source.txt"), "fixture")?;
    let outcome = run_headless(&store, |host| {
        let task = host.start_sandbox_task(
            &work,
            id(),
            vec![check("first", 0), check("last", 0)],
            HookLimits::default(),
        )?;
        fs::rename(&work, root.path().join("original"))?;
        fs::create_dir(&work)?;
        fs::write(work.join("source.txt"), "fixture")?;
        task.request_completion(context(&NativeToolCancellationToken::default()))
    })?;
    assert_eq!(outcome.state, TaskState::Failed);
    let run = History::read_only(&store)?
        .stop_hook_run("run")?
        .ok_or("missing run")?;
    assert_eq!(run.checks[0].state, StopHookCheckState::Failed);
    assert_eq!(run.checks[0].exit_code, None);
    assert_eq!(run.checks[1].state, StopHookCheckState::Pending);
    Ok(())
}

#[test]
fn executable_must_exist_at_admission_and_keep_its_identity() -> Test {
    for initially_present in [true, false] {
        let work = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        let image = work
            .path()
            .join(format!("验证 程序{}", env::consts::EXE_SUFFIX));
        let original = env::current_exe()?;
        fs::write(work.path().join("source.txt"), "fixture")?;
        if initially_present {
            fs::copy(&original, &image)?;
        }
        let command =
            CheckCommand::new("second", image.display().to_string(), vec!["--list".into()]);
        let outcome = run_headless(store.path(), |host| {
            let task = host.start_sandbox_task(
                work.path(),
                id(),
                vec![
                    check("first", 0),
                    SandboxCheck::new(command, OperationClass::ReadOnly),
                    check("last", 0),
                ],
                HookLimits::default(),
            )?;
            if initially_present {
                fs::rename(&image, work.path().join("old"))?;
            }
            fs::copy(&original, &image)?;
            task.request_completion(context(&NativeToolCancellationToken::default()))
        })?;
        assert_eq!(outcome.state, TaskState::Failed);
        let run = History::read_only(store.path())?
            .stop_hook_run("run")?
            .ok_or("missing run")?;
        assert_eq!(run.checks[0].state, StopHookCheckState::Passed);
        assert_eq!(run.checks[1].state, StopHookCheckState::Failed);
        assert_eq!(run.checks[1].exit_code, None);
        assert_eq!(run.checks[2].state, StopHookCheckState::Pending);
    }
    Ok(())
}

#[test]
fn unapproved_external_program_and_uncontained_checks_never_launch() -> Test {
    for impact in [
        OperationClass::ReadOnly,
        OperationClass::HighRisk,
        OperationClass::Unknown,
        OperationClass::Write,
        OperationClass::Delete,
    ] {
        let work = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        let command = CheckCommand::new(
            "blocked",
            env::current_exe()?.display().to_string(),
            vec!["--list".into()],
        );
        let mut item = SandboxCheck::new(command, impact);
        if impact != OperationClass::ReadOnly {
            item = item.approve_external_program_once();
        }
        fs::write(work.path().join("source.txt"), "fixture")?;
        let outcome = run_headless(store.path(), |host| {
            host.start_sandbox_task(
                work.path(),
                id(),
                vec![check("first", 0), item, check("last", 0)],
                HookLimits::default(),
            )?
            .request_completion(context(&NativeToolCancellationToken::default()))
        })?;
        assert_eq!(outcome.state, TaskState::Failed);
        let run = History::read_only(store.path())?
            .stop_hook_run("run")?
            .ok_or("missing run")?;
        assert_eq!(run.checks[0].state, StopHookCheckState::Passed);
        assert_eq!(run.checks[1].state, StopHookCheckState::Failed);
        assert_eq!(run.checks[1].exit_code, None);
        assert!(
            run.checks[1]
                .summary
                .as_deref()
                .is_some_and(|s| s.contains("verification denied"))
        );
        assert_eq!(run.checks[2].state, StopHookCheckState::Pending);
    }
    Ok(())
}

#[test]
fn external_program_approval_cannot_transfer_before_task_admission() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let image = outside
        .path()
        .join(format!("approved{}", env::consts::EXE_SUFFIX));
    let original = env::current_exe()?;
    fs::copy(&original, &image)?;
    let check_once = approved_fixture(CheckCommand::new(
        "approved",
        image.display().to_string(),
        vec!["--list".into()],
    ));
    fs::rename(&image, outside.path().join("prior"))?;
    fs::copy(&original, &image)?;
    fs::write(work.path().join("source.txt"), "fixture")?;
    let outcome = run_headless(store.path(), |host| {
        host.start_sandbox_task(
            work.path(),
            id(),
            vec![check_once, check("last", 0)],
            HookLimits::default(),
        )?
        .request_completion(context(&NativeToolCancellationToken::default()))
    })?;
    assert_eq!(outcome.state, TaskState::Failed);
    let run = History::read_only(store.path())?
        .stop_hook_run("run")?
        .ok_or("missing run")?;
    assert_eq!(run.checks[0].state, StopHookCheckState::Failed);
    assert_eq!(run.checks[0].exit_code, None);
    assert_eq!(run.checks[1].state, StopHookCheckState::Pending);
    Ok(())
}
