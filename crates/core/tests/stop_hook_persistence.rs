use flint_core::{
    CheckCommand, CheckResult, HookLimits, HookOutcome, NativeToolCancellationToken, StopHook,
    StopHookError, StopHookRunContext, StopHookRunIdentity, StopHookRunner,
};
use flint_storage::{History, StopHookCheckState, StopHookRunState};
use std::{error::Error, time::Duration};

type TestResult = std::result::Result<(), Box<dyn Error>>;

struct FakeRunner {
    results: Vec<CheckResult>,
}

impl StopHookRunner for FakeRunner {
    fn run(
        &mut self,
        _check: &CheckCommand,
        _timeout: Duration,
        _cancellation: &NativeToolCancellationToken,
    ) -> Result<CheckResult, StopHookError> {
        if self.results.is_empty() {
            return Err(StopHookError::Runner("missing test result".to_owned()));
        }
        Ok(self.results.remove(0))
    }
}

fn identity(run_id: &str) -> StopHookRunIdentity {
    StopHookRunIdentity {
        run_id: run_id.into(),
        session_id: "session-persisted".into(),
        task_id: "task-persisted".into(),
        turn_id: "turn-persisted".into(),
    }
}

fn result(check_id: &str, exit_code: i32, summary: &str) -> CheckResult {
    CheckResult {
        check_id: check_id.into(),
        exit_code: Some(exit_code),
        timed_out: false,
        cancelled: false,
        summary: summary.into(),
    }
}

fn limits() -> HookLimits {
    HookLimits {
        per_command: Duration::from_secs(1),
        total: Duration::from_secs(3),
        max_cost_micros: None,
        max_repairs: 2,
        max_repeated_errors: 2,
    }
}

#[test]
fn persisted_failure_keeps_exit_code_and_cannot_become_completed() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    let hook = StopHook::new(
        vec![
            CheckCommand::new("compile", "cargo", vec!["check".into()]),
            CheckCommand::new("test", "cargo", vec!["test".into()]),
        ],
        limits(),
    )?;
    let sample_header = format!(
        "{}{}: {}{} {}",
        "Auth", "orization", "Bear", "er", "dummy-fixture-value"
    );
    let mut failure = result("test", 7, &sample_header);
    failure.exit_code = Some(7);
    let mut runner = FakeRunner {
        results: vec![result("compile", 0, "compile ok"), failure],
    };
    let cancellation = NativeToolCancellationToken::default();
    let outcome = hook.run_persisted(
        &mut runner,
        &mut history,
        &identity("persisted-failure"),
        StopHookRunContext {
            cancellation: &cancellation,
            estimated_cost_micros: None,
            repair_attempt: 0,
            repeated_error_count: 0,
        },
    )?;
    assert!(matches!(outcome, HookOutcome::FailedCheck { .. }));
    let stored = history
        .stop_hook_run("persisted-failure")?
        .ok_or("missing persisted validation run")?;
    assert_eq!(stored.state, StopHookRunState::Failed);
    assert_eq!(stored.checks[0].state, StopHookCheckState::Passed);
    assert_eq!(stored.checks[0].exit_code, Some(0));
    assert_eq!(stored.checks[1].state, StopHookCheckState::Failed);
    assert_eq!(stored.checks[1].exit_code, Some(7));
    let summary = stored.checks[1]
        .summary
        .as_deref()
        .ok_or("missing redacted summary")?;
    assert!(summary.contains("redacted"));
    assert!(!summary.contains("dummy-fixture-value"));
    Ok(())
}

#[test]
fn persisted_success_requires_and_records_every_check() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    let hook = StopHook::new(
        vec![
            CheckCommand::new("compile", "cargo", vec!["check".into()]),
            CheckCommand::new("test", "cargo", vec!["test".into()]),
        ],
        limits(),
    )?;
    let mut runner = FakeRunner {
        results: vec![
            result("compile", 0, "compile ok"),
            result("test", 0, "tests ok"),
        ],
    };
    let cancellation = NativeToolCancellationToken::default();
    let outcome = hook.run_persisted(
        &mut runner,
        &mut history,
        &identity("persisted-success"),
        StopHookRunContext {
            cancellation: &cancellation,
            estimated_cost_micros: None,
            repair_attempt: 0,
            repeated_error_count: 0,
        },
    )?;
    assert!(matches!(outcome, HookOutcome::Passed { .. }));
    let stored = history
        .stop_hook_run("persisted-success")?
        .ok_or("missing persisted validation run")?;
    assert_eq!(stored.state, StopHookRunState::Passed);
    assert_eq!(stored.checks.len(), 2);
    assert!(
        stored
            .checks
            .iter()
            .all(|check| check.state == StopHookCheckState::Passed)
    );
    assert!(
        stored
            .checks
            .iter()
            .all(|check| check.started_at_ms.is_some() && check.completed_at_ms.is_some())
    );
    Ok(())
}

#[test]
fn mismatched_runner_identity_is_durable_failure_not_success() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    let hook = StopHook::new(
        vec![CheckCommand::new("compile", "cargo", vec!["check".into()])],
        limits(),
    )?;
    let mut runner = FakeRunner {
        results: vec![result("different-check", 0, "not the configured result")],
    };
    let cancellation = NativeToolCancellationToken::default();
    let outcome = hook.run_persisted(
        &mut runner,
        &mut history,
        &identity("persisted-mismatch"),
        StopHookRunContext {
            cancellation: &cancellation,
            estimated_cost_micros: None,
            repair_attempt: 0,
            repeated_error_count: 0,
        },
    );
    assert!(matches!(outcome, Err(StopHookError::Runner(_))));
    let stored = history
        .stop_hook_run("persisted-mismatch")?
        .ok_or("missing persisted validation run")?;
    assert_eq!(stored.state, StopHookRunState::Failed);
    assert_eq!(stored.checks[0].state, StopHookCheckState::Failed);
    assert_eq!(stored.checks[0].exit_code, None);
    Ok(())
}

#[test]
fn command_timeout_before_total_deadline_is_a_durable_timeout() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    let hook = StopHook::new(vec![CheckCommand::new("test", "unused", vec![])], limits())?;
    let mut runner = FakeRunner {
        results: vec![CheckResult {
            check_id: "test".into(),
            exit_code: None,
            timed_out: true,
            cancelled: false,
            summary: "per-command timeout".into(),
        }],
    };
    let outcome = hook.run_persisted(
        &mut runner,
        &mut history,
        &identity("command-timeout"),
        StopHookRunContext {
            cancellation: &NativeToolCancellationToken::default(),
            estimated_cost_micros: None,
            repair_attempt: 0,
            repeated_error_count: 0,
        },
    )?;
    assert!(matches!(outcome, HookOutcome::FailedCheck { result } if result.timed_out));
    let run = history
        .stop_hook_run("command-timeout")?
        .ok_or("missing run")?;
    assert_eq!(run.state, StopHookRunState::TimedOut);
    assert_eq!(run.checks[0].state, StopHookCheckState::TimedOut);
    Ok(())
}
