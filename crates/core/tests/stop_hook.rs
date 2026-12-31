use flint_core::{
    CheckCommand, CheckResult, HookLimits, HookOutcome, NativeToolCancellationToken,
    ProcessCommandRunner, StopHook, StopHookError, StopHookRunContext, StopHookRunner,
};
use std::time::Duration;

struct FakeRunner {
    results: Vec<CheckResult>,
    calls: Vec<String>,
}

impl StopHookRunner for FakeRunner {
    fn run(
        &mut self,
        check: &CheckCommand,
        _timeout: Duration,
        _cancellation: &NativeToolCancellationToken,
    ) -> Result<CheckResult, StopHookError> {
        self.calls.push(check.id.clone());
        Ok(self.results.remove(0))
    }
}

fn check(id: &str) -> CheckCommand {
    CheckCommand::new(id, "unused", Vec::new())
}

fn result(id: &str, code: Option<i32>, timed_out: bool) -> CheckResult {
    CheckResult {
        check_id: id.to_owned(),
        exit_code: code,
        timed_out,
        cancelled: false,
        summary: String::new(),
    }
}

fn limits() -> HookLimits {
    HookLimits {
        per_command: Duration::from_secs(1),
        total: Duration::from_secs(2),
        max_cost_micros: None,
        max_repairs: 3,
        max_repeated_errors: 2,
    }
}

#[test]
fn failed_check_blocks_pseudo_completion_and_stops_checklist() {
    let hook = StopHook::new(vec![check("compile"), check("test")], limits()).expect("valid hook");
    let cancellation = NativeToolCancellationToken::default();
    let mut runner = FakeRunner {
        results: vec![
            result("compile", Some(1), false),
            result("test", Some(0), false),
        ],
        calls: Vec::new(),
    };

    let outcome = hook
        .run(&mut runner, &cancellation, None)
        .expect("hook result");
    assert!(matches!(outcome, HookOutcome::FailedCheck { .. }));
    assert_eq!(runner.calls, ["compile"]);
}

#[test]
fn cancellation_and_budget_are_terminal_before_dispatch() {
    let hook = StopHook::new(vec![check("test")], limits()).expect("valid hook");
    let cancellation = NativeToolCancellationToken::default();
    cancellation.cancel();
    let mut runner = FakeRunner {
        results: vec![result("test", Some(0), false)],
        calls: Vec::new(),
    };
    assert!(matches!(
        hook.run(&mut runner, &cancellation, None),
        Ok(HookOutcome::Cancelled { .. })
    ));
    assert!(runner.calls.is_empty());

    let budget_hook = StopHook::new(
        vec![check("test")],
        HookLimits {
            max_cost_micros: Some(10),
            ..limits()
        },
    )
    .expect("valid hook");
    assert!(matches!(
        budget_hook.run(
            &mut runner,
            &NativeToolCancellationToken::default(),
            Some(11)
        ),
        Ok(HookOutcome::BudgetExceeded { .. })
    ));
    assert!(runner.calls.is_empty());
}

#[test]
fn repair_and_repeated_error_limits_stop_dispatch() {
    let hook = StopHook::new(
        vec![check("test")],
        HookLimits {
            max_repairs: 1,
            max_repeated_errors: 1,
            ..limits()
        },
    )
    .expect("valid hook");
    let cancellation = NativeToolCancellationToken::default();
    let mut runner = FakeRunner {
        results: vec![result("test", Some(0), false)],
        calls: Vec::new(),
    };
    let context = StopHookRunContext {
        cancellation: &cancellation,
        estimated_cost_micros: None,
        repair_attempt: 2,
        repeated_error_count: 0,
    };
    assert!(matches!(
        hook.run_with_context(&mut runner, context),
        Ok(HookOutcome::BudgetExceeded { .. })
    ));
    assert!(runner.calls.is_empty());
}

#[test]
fn process_runner_records_nonzero_exit_and_redacts_sensitive_output() {
    let sensitive_word = ["sec", "ret"].concat();
    let super_sensitive = format!("super{sensitive_word}");
    let kv_sample = format!("{}={}", ["tok", "en"].concat(), sensitive_word);
    let header_sample = format!(
        "{}{}: {}{} {super_sensitive}",
        "Auth", "orization", "Bear", "er"
    );
    let check = if cfg!(windows) {
        CheckCommand::new(
            "failure",
            "cmd",
            vec![
                "/C".into(),
                format!("echo {kv_sample} & echo {header_sample} & exit /B 7"),
            ],
        )
    } else {
        CheckCommand::new(
            "failure",
            "sh",
            vec![
                "-c".into(),
                format!("echo {kv_sample}; echo {header_sample}; exit 7"),
            ],
        )
    };
    let mut runner = ProcessCommandRunner;
    let result = runner
        .run(
            &check,
            Duration::from_secs(2),
            &NativeToolCancellationToken::default(),
        )
        .expect("child result");
    assert_eq!(result.exit_code, Some(7));
    assert!(!result.timed_out);
    assert!(result.summary.contains("redacted"));
    assert!(!result.summary.contains(&sensitive_word));
    assert!(!result.summary.contains(&super_sensitive));
}

#[test]
fn empty_or_unlaunchable_checks_cannot_pass() {
    assert!(StopHook::new(Vec::new(), limits()).is_err());
    let hook = StopHook::new(
        vec![CheckCommand::new(
            "missing",
            "__flint_missing_check_7f4dc4c2__",
            Vec::new(),
        )],
        limits(),
    )
    .expect("valid configured hook");
    let mut runner = ProcessCommandRunner;
    let outcome = hook
        .run(&mut runner, &NativeToolCancellationToken::default(), None)
        .expect("start failure becomes failed check");
    assert!(matches!(
        outcome,
        HookOutcome::FailedCheck {
            result: CheckResult {
                exit_code: None,
                ..
            }
        }
    ));
}

#[test]
fn process_runner_times_out_a_real_child() {
    let check = if cfg!(windows) {
        CheckCommand::new(
            "sleep",
            "ping",
            vec!["127.0.0.1".into(), "-n".into(), "4".into()],
        )
    } else {
        CheckCommand::new("sleep", "sh", vec!["-c".into(), "sleep 4".into()])
    };
    let mut runner = ProcessCommandRunner;
    let result = runner
        .run(
            &check,
            Duration::from_millis(100),
            &NativeToolCancellationToken::default(),
        )
        .expect("child result");
    assert!(result.timed_out);
    assert_eq!(result.exit_code, None);
}

#[test]
fn process_runner_cancels_and_reaps_a_real_child() {
    let check = if cfg!(windows) {
        CheckCommand::new(
            "sleep",
            "ping",
            vec!["127.0.0.1".into(), "-n".into(), "4".into()],
        )
    } else {
        CheckCommand::new("sleep", "sh", vec!["-c".into(), "sleep 4".into()])
    };
    let cancellation = NativeToolCancellationToken::default();
    let signal = cancellation.clone();
    let cancel_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        signal.cancel();
    });
    let mut runner = ProcessCommandRunner;
    let result = runner
        .run(&check, Duration::from_secs(3), &cancellation)
        .expect("child result");
    cancel_thread.join().expect("cancellation thread");
    assert!(result.cancelled);
    assert_eq!(result.exit_code, None);
}

#[test]
fn hook_total_deadline_limits_each_real_child() {
    let check = if cfg!(windows) {
        CheckCommand::new(
            "slow-check",
            "ping",
            vec!["127.0.0.1".into(), "-n".into(), "4".into()],
        )
    } else {
        CheckCommand::new("slow-check", "sh", vec!["-c".into(), "sleep 4".into()])
    };
    let hook = StopHook::new(
        vec![check],
        HookLimits {
            per_command: Duration::from_secs(3),
            total: Duration::from_millis(100),
            ..limits()
        },
    )
    .expect("valid hook");
    let mut runner = ProcessCommandRunner;
    let outcome = hook
        .run(&mut runner, &NativeToolCancellationToken::default(), None)
        .expect("hook result");
    assert!(matches!(
        outcome,
        HookOutcome::TimedOut {
            active_check: Some(_),
            ..
        }
    ));
}
