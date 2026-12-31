use flint_storage::{
    History, StopHookCheckRecord, StopHookCheckState, StopHookRunRecord, StopHookRunState,
};
use std::error::Error;

type TestResult = std::result::Result<(), Box<dyn Error>>;

fn run(run_id: &str) -> StopHookRunRecord {
    StopHookRunRecord {
        run_id: run_id.into(),
        session_id: "session-1".into(),
        task_id: "task-1".into(),
        turn_id: "turn-1".into(),
        state: StopHookRunState::Running,
        created_at_ms: 100,
        completed_at_ms: None,
        checks: vec![
            StopHookCheckRecord {
                ordinal: 0,
                check_id: "compile".into(),
                program: "cargo".into(),
                args: vec!["check".into(), "--locked".into()],
                state: StopHookCheckState::Pending,
                started_at_ms: None,
                completed_at_ms: None,
                exit_code: None,
                summary: None,
            },
            StopHookCheckRecord {
                ordinal: 1,
                check_id: "test".into(),
                program: "cargo".into(),
                args: vec!["test".into(), "--locked".into()],
                state: StopHookCheckState::Pending,
                started_at_ms: None,
                completed_at_ms: None,
                exit_code: None,
                summary: None,
            },
        ],
    }
}

#[test]
fn persists_checklist_and_results_and_blocks_incomplete_success() -> TestResult {
    let temp = tempfile::tempdir()?;
    {
        let mut history = History::open(temp.path())?;
        let checklist = run("run-1");
        history.start_stop_hook_run(&checklist)?;
        assert!(history.start_stop_hook_run(&checklist).is_err());
        let stored = history.stop_hook_run("run-1")?.ok_or("missing run")?;
        assert_eq!(stored.state, StopHookRunState::Running);
        assert_eq!(stored.checks[0].args, ["check", "--locked"]);
        assert_eq!(stored.checks[1].state, StopHookCheckState::Pending);

        assert!(history.start_stop_hook_check("run-1", "compile", 110)?);
        assert!(!history.start_stop_hook_check("run-1", "compile", 111)?);
        assert!(history.finish_stop_hook_check(
            "run-1",
            "compile",
            StopHookCheckState::Passed,
            Some(0),
            "finished successfully",
            120,
        )?);
        assert!(
            history
                .finish_stop_hook_run("run-1", StopHookRunState::Passed, 121)
                .is_err()
        );
        assert!(history.start_stop_hook_check("run-1", "test", 130)?);
        assert!(history.finish_stop_hook_check(
            "run-1",
            "test",
            StopHookCheckState::Failed,
            Some(7),
            "test command failed",
            140,
        )?);
        assert!(history.finish_stop_hook_run("run-1", StopHookRunState::Failed, 150)?);
    }
    let history = History::open(temp.path())?;
    let stored = history
        .stop_hook_run("run-1")?
        .ok_or("missing persisted run")?;
    assert_eq!(stored.state, StopHookRunState::Failed);
    assert_eq!(stored.completed_at_ms, Some(150));
    assert_eq!(stored.checks[0].exit_code, Some(0));
    assert_eq!(stored.checks[0].state, StopHookCheckState::Passed);
    assert_eq!(stored.checks[1].exit_code, Some(7));
    assert_eq!(stored.checks[1].state, StopHookCheckState::Failed);
    Ok(())
}

#[test]
fn crash_recovery_never_marks_running_validation_as_passed() -> TestResult {
    let temp = tempfile::tempdir()?;
    {
        let mut history = History::open(temp.path())?;
        history.start_stop_hook_run(&run("run-crashed"))?;
        assert!(history.start_stop_hook_check("run-crashed", "compile", 110)?);
    }
    let mut history = History::open(temp.path())?;
    assert_eq!(history.recover_incomplete_stop_hook_runs(500)?, 1);
    let stored = history
        .stop_hook_run("run-crashed")?
        .ok_or("missing recovered run")?;
    assert_eq!(stored.state, StopHookRunState::Interrupted);
    assert_eq!(stored.completed_at_ms, Some(500));
    assert_eq!(stored.checks[0].state, StopHookCheckState::Interrupted);
    assert_eq!(stored.checks[0].exit_code, None);
    assert_eq!(stored.checks[1].state, StopHookCheckState::Pending);
    assert_eq!(history.recover_incomplete_stop_hook_runs(600)?, 0);
    Ok(())
}

#[test]
fn schema_v5_migrates_to_durable_stop_hook_tables() -> TestResult {
    let temp = tempfile::tempdir()?;
    {
        let history = History::open(temp.path())?;
        drop(history);
    }
    let db = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    db.execute_batch(
        "DROP TABLE session_events; DROP TABLE ask_requests; DROP TABLE native_effects;
         ALTER TABLE permission_requests DROP COLUMN revocation_reason;
         ALTER TABLE permission_requests DROP COLUMN revoked_at_ms;
         DROP TABLE task_executions;
         DROP INDEX stop_hook_checks_by_run_state;
         DROP INDEX stop_hook_runs_by_task_time;
         DROP TABLE stop_hook_checks;
         DROP TABLE stop_hook_runs;
         PRAGMA user_version=5;",
    )?;
    drop(db);
    let history = History::open(temp.path())?;
    assert_eq!(history.schema_version(), 11);
    assert!(history.stop_hook_run("missing")?.is_none());
    Ok(())
}

#[test]
fn migrate_v6_preserves_historical_runs_without_creating_successful_tasks() -> TestResult {
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    let old = run("old");
    history.start_stop_hook_run(&old)?;
    drop(history);
    let db = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    db.execute_batch(
        "DROP TABLE session_events; DROP TABLE ask_requests; DROP TABLE native_effects;
         ALTER TABLE permission_requests DROP COLUMN revocation_reason;
         ALTER TABLE permission_requests DROP COLUMN revoked_at_ms;
         DROP TABLE task_executions; PRAGMA user_version=6;",
    )?;
    drop(db);
    assert_eq!(History::read_only(temp.path())?.schema_version(), 6);
    let mut history = History::open(temp.path())?;
    assert_eq!(history.schema_version(), 11);
    assert_eq!(history.stop_hook_run("old")?, Some(old));
    assert!(history.execution_state("old")?.is_none());
    assert!(
        history
            .start_execution("session-1", "task-1", "turn-1", "old", 110)
            .is_err()
    );
    assert_eq!(history.recover_incomplete_stop_hook_runs(120)?, 1);
    Ok(())
}

#[test]
fn execution_rejects_rebinding_and_cannot_resume_uncertain_work() -> TestResult {
    use flint_protocol::TaskState;
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    history.start_execution("session-1", "task-1", "turn-1", "bound", 90)?;
    assert!(
        history
            .start_execution("session-1", "task-1", "turn-2", "different", 91)
            .is_err()
    );
    let mut other = run("bound");
    other.turn_id = "turn-2".into();
    assert!(history.start_stop_hook_run(&other).is_err());
    assert!(history.start_stop_hook_run(&run("different")).is_err());
    assert!(history.stop_hook_run("bound")?.is_none());
    assert_eq!(history.execution_state("bound")?, Some(TaskState::Running));
    assert_eq!(history.recover_incomplete_stop_hook_runs(120)?, 0);
    assert_eq!(
        history.execution_state("bound")?,
        Some(TaskState::Recovering)
    );
    assert!(history.start_stop_hook_run(&run("bound")).is_err());
    Ok(())
}

#[test]
fn successful_subset_or_rewritten_argv_cannot_commit_completion() -> TestResult {
    use flint_protocol::TaskState;
    for fault in [
        "DELETE FROM stop_hook_checks WHERE check_id='test'",
        "UPDATE stop_hook_checks SET args_json='[]' WHERE check_id='test'",
        "UPDATE stop_hook_checks SET exit_code=NULL WHERE check_id='test'",
    ] {
        let temp = tempfile::tempdir()?;
        let mut history = History::open(temp.path())?;
        history.start_execution("session-1", "task-1", "turn-1", "bound", 90)?;
        history.start_stop_hook_run(&run("bound"))?;
        for name in ["compile", "test"] {
            assert!(history.start_stop_hook_check("bound", name, 110)?);
            assert!(history.finish_stop_hook_check(
                "bound",
                name,
                StopHookCheckState::Passed,
                Some(0),
                "ok",
                120
            )?);
        }
        let db = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
        db.execute_batch(fault)?;
        assert!(
            history
                .finish_stop_hook_run("bound", StopHookRunState::Passed, 130)
                .is_err()
        );
        assert_eq!(
            history.execution_state("bound")?,
            Some(TaskState::Verifying)
        );
        assert_eq!(
            history.stop_hook_run("bound")?.ok_or("missing run")?.state,
            StopHookRunState::Running
        );
    }
    Ok(())
}

#[test]
fn v8_snapshot_migration_does_not_invent_results_or_allow_unconfirmed_replay() -> TestResult {
    use flint_storage::{SnapshotFile, SnapshotRecord, StoredBytes};
    let root = tempfile::tempdir()?;
    let target = root.path().join("file.txt");
    std::fs::write(&target, b"before")?;
    let target = std::fs::canonicalize(target)?;
    let mut history = History::open(root.path())?;
    let batch = history.begin()?;
    for name in ["legacy", "new", "unconfirmed", "retry"] {
        batch.add_snapshot(&SnapshotRecord {
            snapshot_id: name.into(),
            session_id: "session-1".into(),
            task_id: "task-1".into(),
            turn_id: "turn-1".into(),
            operation_fingerprint: [1; 32],
            created_at_ms: 100,
            files: vec![SnapshotFile {
                path: target.display().to_string(),
                existed: true,
                read_only: false,
                content: StoredBytes::Inline(b"before".to_vec()),
            }],
        })?;
    }
    batch.commit()?;
    drop(history);
    let db = rusqlite::Connection::open(root.path().join("history.sqlite3"))?;
    db.execute_batch("DROP TABLE session_events; DROP TABLE ask_requests; DROP TABLE native_effects; PRAGMA user_version=8;")?;
    let old = History::read_only(root.path())?;
    assert_eq!(old.schema_version(), 8);
    assert!(matches!(
        old.unconfirmed_native_effect("session-1", "task-1"),
        Err(flint_storage::HistoryError::Version(9))
    ));
    let original = old.snapshot("legacy")?.ok_or("missing old snapshot")?;
    drop(old);
    let mut history = History::open(root.path())?;
    assert_eq!(history.schema_version(), 11);
    assert_eq!(history.snapshot("legacy")?, Some(original));
    assert_eq!(
        db.query_row("SELECT count(*) FROM native_effects", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    history.start_execution("session-1", "task-1", "turn-1", "run", 100)?;
    assert!(
        history
            .begin_native_effect("new", "call-1", "delete_file", None)
            .is_err()
    );
    history
        .begin_native_effect("new", "call-1", "write_file", None)?
        .complete()?;
    assert!(
        history
            .unconfirmed_native_effect("session-1", "task-1")?
            .is_none()
    );
    assert!(
        history
            .begin_native_effect("retry", "call-1", "write_file", None)
            .is_err()
    );
    {
        let _in_flight =
            history.begin_native_effect("unconfirmed", "call-2", "apply_patch", None)?;
        let observer = History::read_only(root.path())?;
        let audit = observer
            .unconfirmed_native_effect("session-1", "task-1")?
            .ok_or("missing live intent")?;
        assert_eq!(audit.snapshot_id, "unconfirmed");
        assert_eq!(audit.session_id, "session-1");
        assert_eq!(audit.task_id, "task-1");
        assert_eq!(audit.turn_id, "turn-1");
        assert_eq!(audit.call_id, "call-2");
        assert_eq!(audit.operation, "apply_patch");
        assert!(audit.approval_id.is_none());
        let started: i64 = db.query_row(
            "SELECT started_at_ms FROM native_effects WHERE snapshot_id='unconfirmed'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(audit.started_at_ms, u64::try_from(started)?);
        assert!(
            observer
                .unconfirmed_native_effect("other", "task-1")?
                .is_none()
        );
        assert!(
            observer
                .unconfirmed_native_effect("session-1", "other")?
                .is_none()
        );
        assert_eq!(
            observer
                .unconfirmed_native_snapshot("session-1", "task-1")?
                .as_deref(),
            Some("unconfirmed")
        );
        assert_eq!(
            observer.unconfirmed_native_snapshot("session-1", "other")?,
            None
        );
    }
    drop(history);
    let mut reopened = History::open(root.path())?;
    assert!(
        reopened
            .begin_native_effect("retry", "call-3", "write_file", None)
            .is_err()
    );
    assert!(reopened.start_stop_hook_run(&run("run")).is_err());
    assert!(reopened.stop_hook_run("run")?.is_none());
    reopened.recover_incomplete_stop_hook_runs(200)?;
    assert_eq!(
        reopened
            .unconfirmed_native_snapshot("session-1", "task-1")?
            .as_deref(),
        Some("unconfirmed")
    );
    Ok(())
}
