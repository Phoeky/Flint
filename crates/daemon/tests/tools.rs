#[path = "tools/approval.rs"]
mod approval;

use flint_core::{
    CheckCommand, HookLimits, NativeToolCancellationToken as Token, NativeToolError,
    NativeToolResult as Outcome, OperationClass, PermissionReason, SandboxCheck,
    StopHookRunContext, StopHookRunIdentity,
};
use flint_daemon::{ExecutionError, ToolCall, run_headless};
use flint_protocol::TaskState;
use flint_storage::{History, PermissionRequestState, PermissionRevocation, StoredBytes};
use std::{error::Error, fs, path::Path};

type Test = Result<(), Box<dyn Error>>;
fn id() -> StopHookRunIdentity {
    StopHookRunIdentity {
        run_id: "run".into(),
        session_id: "session".into(),
        task_id: "task".into(),
        turn_id: "turn".into(),
    }
}
fn checks() -> Vec<SandboxCheck> {
    #[cfg(windows)]
    let check = CheckCommand::new(
        "check",
        std::env::var("ComSpec").expect("Windows shell"),
        vec!["/D".into(), "/C".into(), "exit /B 0".into()],
    );
    #[cfg(target_os = "macos")]
    let check = CheckCommand::new("check", "/usr/bin/true", vec![]);
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let check = CheckCommand::new("check", "/bin/true", vec![]);
    vec![SandboxCheck::new(check, OperationClass::ReadOnly).approve_external_program_once()]
}
fn delete() -> ToolCall {
    ToolCall::Delete {
        path: "记录.txt".into(),
    }
}
fn context(token: &Token) -> StopHookRunContext<'_> {
    StopHookRunContext {
        cancellation: token,
        estimated_cost_micros: None,
        repair_attempt: 0,
        repeated_error_count: 0,
    }
}
fn request(result: Outcome) -> String {
    let Outcome::AwaitingApproval { request, .. } = result else {
        panic!("approval required")
    };
    request.request_id
}

#[test]
fn chinese_path_delete_requires_exact_reply_and_durable_snapshot() -> Test {
    let root = tempfile::tempdir()?;
    let work = root.path().join("工作 目录");
    let store = root.path().join("历史");
    fs::create_dir(&work)?;
    let file = work.join("记录.txt");
    run_headless(&store, |host| {
        let mut task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
        let reader = History::read_only(&store)?;
        assert!(matches!(
            task.call(
                ToolCall::Write {
                    path: "记录.txt".into(),
                    bytes: "中文内容".as_bytes().to_vec()
                },
                Token::default()
            )?,
            Outcome::Completed {
                snapshot_id: Some(_),
                ..
            }
        ));
        let read = task.call(
            ToolCall::Read {
                path: "记录.txt".into(),
                offset: 0,
                max_bytes: 128,
            },
            Token::default(),
        )?;
        assert!(matches!(read,Outcome::Completed {output,..} if output=="中文内容"));
        let first = request(task.call(delete(), Token::default())?);
        assert_eq!(
            reader.execution_state("run")?,
            Some(TaskState::AwaitingApproval)
        );
        assert!(task.call(delete(), Token::default()).is_err());
        assert!(task.reply("other", true).is_err());
        assert!(matches!(task.reply(&first, false)?, Outcome::Denied { .. }));
        assert_eq!(fs::read_to_string(&file)?, "中文内容");
        let second = request(task.call(delete(), Token::default())?);
        assert_ne!(first, second);
        let Outcome::Completed {
            snapshot_id: Some(snapshot),
            ..
        } = task.reply(&second, true)?
        else {
            panic!("missing snapshot")
        };
        assert!(!file.exists());
        assert!(task.reply(&second, true).is_err());
        let grant = reader
            .permission_request(&second)?
            .expect("durable approval");
        assert_eq!(grant.state, PermissionRequestState::Consumed);
        let db = rusqlite::Connection::open(store.join("history.sqlite3")).expect("audit reader");
        let confirmed: i64 = db
            .query_row(
                "SELECT count(*) FROM native_effects WHERE session_id='session' AND task_id='task'
             AND turn_id='turn' AND completed_at_ms >= started_at_ms AND (
                (operation='write_file' AND approval_id IS NULL) OR
                (operation='delete_file' AND snapshot_id=?1 AND approval_id=?2))",
                [&snapshot, &second],
                |row| row.get(0),
            )
            .expect("confirmed effects");
        assert_eq!(confirmed, 2);
        let before = reader.snapshot(&snapshot)?.expect("durable snapshot");
        assert_eq!(before.operation_fingerprint, grant.operation_fingerprint);
        assert_eq!(
            before.files[0].content,
            StoredBytes::Inline("中文内容".as_bytes().to_vec())
        );
        assert_eq!(
            task.request_completion(context(&Token::default()))?.state,
            TaskState::Completed
        );
        Ok(())
    })?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn delete_needs_exclusive_leaf_before_consuming_approval() -> Test {
    let root = tempfile::tempdir()?;
    let work = root.path().join("工作区");
    let store = root.path().join("历史");
    fs::create_dir(&work)?;
    let target = work.join("记录.txt");
    fs::write(&target, b"original")?;
    run_headless(&store, |host| {
        let mut task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        // File::open shares deletion. A path unlink can succeed while this reader
        // lives, but a disposition that relies on last close must not be deferred.
        let reader = fs::File::open(&target)?;
        let result = task.reply(&pending, true);
        assert!(
            matches!(result, Err(ExecutionError::Native(NativeToolError::Io(_)))),
            "delete did not require exclusive ownership of the verified leaf"
        );
        drop(reader);
        assert_eq!(fs::read(&target)?, b"original");
        let history = History::read_only(&store)?;
        let ticket = history.permission_request(&pending)?.expect("ticket");
        assert_eq!(ticket.state, PermissionRequestState::Denied);
        assert!(ticket.consumed_at_ms.is_none());
        assert!(matches!(
            history.permission_revocation(&pending)?,
            Some((PermissionRevocation::Invalidated, _))
        ));
        assert!(task.reply(&pending, true).is_err());
        assert!(task.call(delete(), Token::default()).is_err());
        assert!(task.request_completion(context(&Token::default())).is_err());
        Ok(())
    })?;
    fs::rename(&target, work.join("保留.txt"))?;
    Ok(())
}

#[test]
fn failed_approval_consume_releases_delete_guard_without_deleting() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, b"original")?;
    run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        let db = rusqlite::Connection::open(store.path().join("history.sqlite3")).expect("fixture");
        db.execute_batch(
            "CREATE TRIGGER fail_consume BEFORE UPDATE ON permission_requests
            WHEN NEW.state='consumed' BEGIN SELECT RAISE(ABORT,'injected consume failure'); END;",
        )
        .expect("inject");
        assert!(
            task.reply(&pending, true)
                .is_err_and(|error| error.to_string().contains("injected consume failure"))
        );
        let reader = History::read_only(store.path())?;
        assert!(matches!(
            reader.permission_revocation(&pending)?,
            Some((PermissionRevocation::Invalidated, _))
        ));
        assert_eq!(fs::read(&target)?, b"original");
        fs::rename(&target, work.path().join("原件.txt"))?;
        assert!(task.request_completion(context(&Token::default())).is_err());
        Ok(())
    })?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn failed_readonly_disposition_keeps_original_and_never_replays_consumed_grant() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, b"original")?;
    let original = fs::metadata(&target)?.permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&target, readonly)?;
    run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        assert!(matches!(
            task.reply(&pending, true),
            Err(ExecutionError::Native(NativeToolError::Io(_)))
        ));
        let reader = History::read_only(store.path())?;
        let ticket = reader.permission_request(&pending)?.expect("ticket");
        assert_eq!(ticket.state, PermissionRequestState::Consumed);
        assert_eq!(reader.permission_revocation(&pending)?, None);
        let audit = reader
            .unconfirmed_native_effect("session", "task")?
            .expect("unconfirmed deletion");
        assert_eq!(audit.operation, "delete_file");
        assert_eq!(audit.call_id, "run:1");
        assert!(audit.approval_id.as_deref() == Some(pending.as_str()));
        assert!(
            reader
                .unconfirmed_native_snapshot("session", "task")?
                .as_ref()
                == Some(&audit.snapshot_id)
        );
        assert!(fs::metadata(&target)?.permissions().readonly());
        assert_eq!(fs::read(&target)?, b"original");
        fs::set_permissions(&target, original)?;
        assert!(task.reply(&pending, true).is_err());
        assert!(task.call(delete(), Token::default()).is_err());
        assert!(task.request_completion(context(&Token::default())).is_err());
        Ok(())
    })?;
    // Observe before any recovery owner opens the store. A disposition error
    // after a consumed grant must not be published as an idle running task.
    let observer = History::read_only(store.path())?;
    assert_eq!(
        observer.execution_state("run")?,
        Some(TaskState::Recovering)
    );
    assert_eq!(fs::read(&target)?, b"original");
    Ok(())
}

#[test]
fn pending_grant_blocks_completion_and_is_revoked_at_exclusive_restart() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    fs::write(work.path().join("记录.txt"), "old")?;
    let pending = run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        assert!(matches!(
            task.request_completion(context(&Token::default())),
            Err(ExecutionError::Approval)
        ));
        Ok(pending)
    })?;
    run_headless(store.path(), |host| {
        assert_eq!(host.state("run")?, Some(TaskState::Recovering));
        Ok(())
    })?;
    let history = History::read_only(store.path())?;
    assert_eq!(
        history
            .permission_request(&pending)?
            .ok_or("lost grant")?
            .state,
        PermissionRequestState::Denied
    );
    assert!(history.stop_hook_run("run")?.is_none());
    assert_eq!(fs::read_to_string(work.path().join("记录.txt"))?, "old");
    Ok(())
}

#[test]
fn replacement_after_approval_request_cannot_be_deleted_or_reported_as_complete() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, "old")?;
    run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        fs::rename(&target, work.path().join("prior"))?;
        fs::write(&target, "old")?;
        assert!(matches!(
            task.reply(&pending, true),
            Err(ExecutionError::Native(NativeToolError::ApprovalMismatch))
        ));
        assert!(matches!(
            History::read_only(store.path())?.permission_revocation(&pending)?,
            Some((PermissionRevocation::Invalidated, _))
        ));
        assert!(task.request_completion(context(&Token::default())).is_err());
        Ok(())
    })?;
    assert_eq!(fs::read_to_string(target)?, "old");
    Ok(())
}

#[cfg(windows)]
fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    let out = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(from)
        .arg(to)
        .output()?;
    if !out.status.success() {
        return Err(std::io::Error::other("cannot create fixture junction"));
    }
    Ok(())
}
#[cfg(unix)]
fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, from)
}

#[test]
fn denied_redispatch_must_invalidate_the_unconsumed_approval_before_returning() -> Test {
    let root = tempfile::tempdir()?;
    let work = root.path().join("work");
    let store = root.path().join("store");
    let outside = root.path().join("outside");
    let nested = work.join("nested");
    fs::create_dir_all(&nested)?;
    fs::create_dir(&outside)?;
    fs::write(nested.join("记录.txt"), b"original")?;
    fs::write(outside.join("记录.txt"), b"outside")?;
    run_headless(&store, |host| {
        let mut task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
        let pending = request(task.call(
            ToolCall::Delete {
                path: "nested/记录.txt".into(),
            },
            Token::default(),
        )?);
        fs::rename(&nested, work.join("prior"))?;
        link(&nested, &outside)?;
        assert!(matches!(
            task.reply(&pending, true)?,
            Outcome::Denied {
                reason: PermissionReason::OutsideWorkspace
            }
        ));
        let reader = History::read_only(&store)?;
        let ticket = reader.permission_request(&pending)?.expect("ticket");
        assert_eq!(ticket.state, PermissionRequestState::Denied);
        assert!(ticket.consumed_at_ms.is_none());
        assert!(matches!(
            reader.permission_revocation(&pending)?,
            Some((PermissionRevocation::Invalidated, _))
        ));
        assert!(task.reply(&pending, true).is_err());
        assert_eq!(reader.execution_state("run")?, Some(TaskState::Running));
        Ok(())
    })?;
    assert_eq!(fs::read(work.join("prior/记录.txt"))?, b"original");
    assert_eq!(fs::read(outside.join("记录.txt"))?, b"outside");
    Ok(())
}

#[test]
fn outside_junction_blocks_writes_and_deletes_and_read_is_single_use() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("file.txt"), "external fixture")?;
    link(&work.path().join("jump"), outside.path())?;
    run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        for op in [
            ToolCall::Write {
                path: "jump/new.txt".into(),
                bytes: vec![1],
            },
            ToolCall::Delete {
                path: "jump/file.txt".into(),
            },
        ] {
            assert_eq!(
                task.call(op, Token::default())?,
                Outcome::Denied {
                    reason: PermissionReason::OutsideWorkspace
                }
            );
        }
        let call = || ToolCall::Read {
            path: "jump/file.txt".into(),
            offset: 0,
            max_bytes: 64,
        };
        let pending = request(task.call(call(), Token::default())?);
        assert!(
            matches!(task.reply(&pending,true)?,Outcome::Completed {output,..} if output=="external fixture")
        );
        let next = request(task.call(call(), Token::default())?);
        assert!(task.reply(&pending, true).is_err());
        assert!(matches!(task.reply(&next, false)?, Outcome::Denied { .. }));
        Ok(())
    })?;
    assert!(!outside.path().join("new.txt").exists());
    assert_eq!(
        fs::read_to_string(outside.path().join("file.txt"))?,
        "external fixture"
    );
    Ok(())
}

#[test]
fn replacing_workspace_cannot_redirect_any_native_call() -> Test {
    let mut accepted = Vec::new();
    for (name, call) in [
        (
            "read",
            ToolCall::Read {
                path: "记录.txt".into(),
                offset: 0,
                max_bytes: 64,
            },
        ),
        (
            "write",
            ToolCall::Write {
                path: "new.txt".into(),
                bytes: b"unexpected".to_vec(),
            },
        ),
        (
            "patch",
            ToolCall::Patch {
                path: "记录.txt".into(),
                patch: "@@ -1,1 +1,1 @@\n-fixture\n+changed".into(),
            },
        ),
        ("delete", delete()),
        (
            "glob",
            ToolCall::Glob {
                pattern: "*.txt".into(),
            },
        ),
        (
            "search",
            ToolCall::Search {
                root: ".".into(),
                needle: "fixture".into(),
            },
        ),
    ] {
        let root = tempfile::tempdir()?;
        let work = root.path().join("工作区");
        let store = root.path().join("store");
        fs::create_dir(&work)?;
        fs::write(work.join("记录.txt"), "fixture")?;
        run_headless(&store, |host| {
            let mut task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
            fs::rename(&work, root.path().join("previous"))?;
            fs::create_dir(&work)?;
            fs::write(work.join("记录.txt"), "fixture")?;
            if !matches!(
                task.call(call, Token::default()),
                Err(ExecutionError::Native(NativeToolError::TargetChanged))
            ) || work.join("new.txt").exists()
                || fs::read_to_string(work.join("记录.txt"))? != "fixture"
                || !matches!(
                    task.request_completion(context(&Token::default())),
                    Err(ExecutionError::Approval)
                )
            {
                accepted.push(name);
            }
            Ok(())
        })?;
    }
    assert!(
        accepted.is_empty(),
        "accepted redirected operations: {accepted:?}"
    );
    Ok(())
}

#[test]
fn pinned_nested_patch_keeps_exact_snapshot_and_releases_handles() -> Test {
    let root = tempfile::tempdir()?;
    let work = root.path().join("工作区");
    let store = root.path().join("store");
    let nested = work.join("资料");
    let target = nested.join("记录.txt");
    fs::create_dir_all(&nested)?;
    fs::write(&target, "初稿\r\n")?;
    run_headless(&store, |host| {
        let mut task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
        let result = task.call(
            ToolCall::Patch {
                path: "资料/记录.txt".into(),
                patch: "@@ -1,1 +1,1 @@\n-初稿\n+定稿".into(),
            },
            Token::default(),
        )?;
        let Outcome::Completed {
            snapshot_id: Some(snapshot),
            ..
        } = result
        else {
            panic!("expected completed patch with snapshot");
        };
        let before = History::read_only(&store)?
            .snapshot(&snapshot)?
            .expect("snapshot");
        assert_eq!(
            before.files[0].content,
            StoredBytes::Inline("初稿\r\n".as_bytes().to_vec())
        );
        let db = rusqlite::Connection::open(store.join("history.sqlite3")).expect("audit reader");
        let confirmed: bool = db.query_row(
            "SELECT operation='apply_patch' AND completed_at_ms >= started_at_ms FROM native_effects WHERE snapshot_id=?1",
            [&snapshot], |row| row.get(0),
        ).expect("confirmed patch");
        assert!(confirmed);
        assert_eq!(fs::read_to_string(&target)?, "定稿\r\n");
        fs::rename(&nested, work.join("归档"))?;
        assert_eq!(
            task.request_completion(context(&Token::default()))?.state,
            TaskState::Completed
        );
        Ok(())
    })?;
    Ok(())
}

#[test]
fn ending_headless_session_revokes_pending_request_without_reopening_worker() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, "original")?;
    let pending = run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        Ok(request(task.call(delete(), Token::default())?))
    })?;
    let reader = History::read_only(store.path())?;
    let record = reader
        .permission_request(&pending)?
        .ok_or("missing request")?;
    assert_eq!(record.state, PermissionRequestState::Denied);
    assert!(record.resolved_at_ms.is_some());
    assert!(record.consumed_at_ms.is_none());
    assert!(matches!(
        reader.permission_revocation(&pending)?,
        Some((PermissionRevocation::Disconnected, _))
    ));
    assert_eq!(fs::read_to_string(target)?, "original");
    Ok(())
}

#[test]
fn panicking_callback_revokes_live_grants_before_the_next_owner_starts() -> Test {
    for already_approved in [false, true] {
        let work = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        let target = work.path().join("记录.txt");
        fs::write(&target, b"original")?;
        let mut pending = None;
        let outcome = run_headless::<()>(store.path(), |host| {
            let mut task =
                host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
            let Outcome::AwaitingApproval { request, .. } =
                task.call(delete(), Token::default())?
            else {
                return Err(ExecutionError::Approval);
            };
            if already_approved {
                // Fixture for the gap between recording a decision and consuming it.
                assert!(History::open(store.path())?.reply_permission_request(
                    &request.request_id,
                    &request.session_id,
                    &request.task_id,
                    true,
                    request.created_at_ms
                )?);
            }
            pending = Some(request.request_id);
            panic!("injected control callback failure");
        });
        assert!(matches!(outcome, Err(ExecutionError::Worker)));
        let ticket = pending.ok_or("did not reach callback failure")?;
        // Use a read-only observer, not a second owner that would repair the state.
        let reader = History::read_only(store.path())?;
        let record = reader
            .permission_request(&ticket)?
            .ok_or("missing approval")?;
        assert_eq!(record.state, PermissionRequestState::Denied);
        assert!(record.consumed_at_ms.is_none());
        if already_approved {
            assert_eq!(record.resolved_at_ms, Some(record.created_at_ms));
        }
        let audit = reader.permission_revocation(&ticket)?;
        assert!(matches!(
            audit,
            Some((PermissionRevocation::Interrupted, _))
        ));
        assert_eq!(reader.execution_state("run")?, Some(TaskState::Recovering));
        assert!(reader.stop_hook_run("run")?.is_none());
        run_headless(store.path(), |host| {
            assert_eq!(host.state("run")?, Some(TaskState::Recovering));
            Ok(())
        })?;
        assert_eq!(reader.permission_revocation(&ticket)?, audit);
        assert_eq!(fs::read(&target)?, b"original");
    }
    Ok(())
}

#[test]
fn panic_recovery_sql_failure_rolls_back_and_next_owner_reconciles_without_replay() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, b"original")?;
    let mut pending = None;
    let result = run_headless::<()>(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        pending = Some(request(task.call(delete(), Token::default())?));
        // Fail after the recovery transaction has attempted to revoke the ticket.
        let db = rusqlite::Connection::open(store.path().join("history.sqlite3")).expect("fixture");
        db.execute_batch("CREATE TRIGGER fail_interruption BEFORE UPDATE ON task_executions
            WHEN NEW.state='recovering' BEGIN SELECT RAISE(ABORT,'injected interruption failure'); END;")
            .expect("inject");
        panic!("injected control callback failure");
    });
    assert!(matches!(result, Err(ExecutionError::WorkerRecovery(source))
        if source.to_string().contains("injected interruption failure")));
    let ticket = pending.ok_or("missing approval")?;
    let reader = History::read_only(store.path())?;
    assert_eq!(reader.permission_revocation(&ticket)?, None);
    assert_eq!(
        reader.execution_state("run")?,
        Some(TaskState::AwaitingApproval)
    );
    assert!(
        run_headless(store.path(), |_| -> Result<(), ExecutionError> {
            panic!("must not dispatch when startup recovery fails")
        })
        .is_err_and(|err| matches!(err, ExecutionError::History(_)))
    );
    let db = rusqlite::Connection::open(store.path().join("history.sqlite3"))?;
    db.execute_batch("DROP TRIGGER fail_interruption")?;
    run_headless(store.path(), |host| {
        assert_eq!(host.state("run")?, Some(TaskState::Recovering));
        Ok(())
    })?;
    let record = reader.permission_request(&ticket)?.ok_or("ticket")?;
    assert_eq!(record.state, PermissionRequestState::Denied);
    assert!(record.consumed_at_ms.is_none());
    assert!(matches!(
        reader.permission_revocation(&ticket)?,
        Some((PermissionRevocation::Interrupted, _))
    ));
    assert!(reader.stop_hook_run("run")?.is_none());
    assert_eq!(fs::read(target)?, b"original");
    Ok(())
}

#[test]
fn late_reply_revokes_expired_request_while_owner_is_still_running() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, "original")?;
    run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        // Backdate just this isolated ticket; leave the worker clock and checks untouched.
        let db = rusqlite::Connection::open(store.path().join("history.sqlite3")).expect("fixture");
        assert_eq!(db.execute("UPDATE permission_requests SET created_at_ms=1,expires_at_ms=2 WHERE request_id=?1", [&pending]).expect("backdate"), 1);
        let reply = task.reply(&pending, true);
        assert!(!matches!(reply, Ok(Outcome::Completed { .. })));
        let reader = History::read_only(store.path())?;
        let record = reader
            .permission_request(&pending)?
            .expect("missing request");
        assert_eq!(record.state, PermissionRequestState::Denied);
        assert!(record.resolved_at_ms.is_some());
        assert!(record.consumed_at_ms.is_none());
        assert!(matches!(
            reader.permission_revocation(&pending)?,
            Some((PermissionRevocation::Expired, _))
        ));
        assert!(task.reply(&pending, true).is_err());
        Ok(())
    })?;
    assert_eq!(fs::read_to_string(target)?, "original");
    Ok(())
}

#[test]
fn same_session_tasks_cannot_exchange_grants_and_idle_poll_expires_only_its_own() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, b"original")?;
    let first = run_headless(store.path(), |host| {
        let first = {
            let mut task =
                host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
            request(task.call(delete(), Token::default())?)
        };
        let second_id = StopHookRunIdentity {
            run_id: "second-run".into(),
            task_id: "second-task".into(),
            ..id()
        };
        let mut task =
            host.start_sandbox_task(work.path(), second_id, checks(), HookLimits::default())?;
        let second = request(task.call(delete(), Token::default())?);
        assert!(matches!(
            task.reply(&first, true),
            Err(ExecutionError::Approval)
        ));
        let reader = History::read_only(store.path())?;
        for ticket in [&first, &second] {
            assert_eq!(
                reader.permission_request(ticket)?.expect("ticket").state,
                PermissionRequestState::Pending
            );
        }
        // No reply arrives. Explicitly drive the host tick after backdating only
        // the second fixture, without changing the production clock or deadline.
        let db = rusqlite::Connection::open(store.path().join("history.sqlite3")).expect("fixture");
        assert_eq!(db.execute("UPDATE permission_requests SET created_at_ms=1,expires_at_ms=2 WHERE request_id=?1", [&second]).expect("backdate"), 1);
        assert!(task.poll_approval()?);
        assert!(!task.poll_approval()?);
        assert!(task.reply(&second, true).is_err());
        assert!(matches!(
            reader.permission_revocation(&second)?,
            Some((PermissionRevocation::Expired, _))
        ));
        assert_eq!(
            reader.execution_state("second-run")?,
            Some(TaskState::Running)
        );
        assert_eq!(
            reader.execution_state("run")?,
            Some(TaskState::AwaitingApproval)
        );
        Ok(first)
    })?;
    let history = History::read_only(store.path())?;
    assert!(matches!(
        history.permission_revocation(&first)?,
        Some((PermissionRevocation::Disconnected, _))
    ));
    assert_eq!(fs::read(&target)?, b"original");
    Ok(())
}

#[test]
fn disconnect_and_cancel_revoke_only_the_live_invocation() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, "original")?;
    run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let reader = History::read_only(store.path())?;
        for reason in [
            PermissionRevocation::Disconnected,
            PermissionRevocation::Cancelled,
        ] {
            let token = Token::default();
            let pending = request(task.call(delete(), token.clone())?);
            assert!(!task.poll_approval()?);
            if reason == PermissionRevocation::Disconnected {
                assert!(task.approval_client_disconnected()?);
                assert!(!task.approval_client_disconnected()?);
            } else {
                token.cancel();
                assert!(task.poll_approval()?);
                assert!(!task.poll_approval()?);
            }
            let record = reader.permission_request(&pending)?.expect("audit ticket");
            assert_eq!(record.state, PermissionRequestState::Denied);
            assert_eq!(
                reader.permission_revocation(&pending)?,
                Some((reason, record.resolved_at_ms.expect("resolution time")))
            );
            assert!(task.reply(&pending, true).is_err());
            assert_eq!(reader.execution_state("run")?, Some(TaskState::Running));
            assert_eq!(fs::read_to_string(&target)?, "original");
        }
        let rejected = request(task.call(delete(), Token::default())?);
        assert!(matches!(
            task.reply(&rejected, false)?,
            Outcome::Denied { .. }
        ));
        assert_eq!(reader.permission_revocation(&rejected)?, None);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn revocation_sql_error_blocks_late_approval_and_completion() -> Test {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let target = work.path().join("记录.txt");
    fs::write(&target, "original")?;
    let pending = run_headless(store.path(), |host| {
        let mut task =
            host.start_sandbox_task(work.path(), id(), checks(), HookLimits::default())?;
        let pending = request(task.call(delete(), Token::default())?);
        let db = rusqlite::Connection::open(store.path().join("history.sqlite3")).expect("fixture");
        db.execute_batch("CREATE TRIGGER fail_revoke BEFORE UPDATE ON permission_requests
            WHEN NEW.revocation_reason IS NOT NULL BEGIN SELECT RAISE(ABORT,'injected revocation failure'); END;").expect("inject");
        assert!(
            task.approval_client_disconnected()
                .expect_err("audit failure")
                .to_string()
                .contains("injected revocation failure")
        );
        db.execute_batch("DROP TRIGGER fail_revoke")
            .expect("clear injection");
        assert!(task.reply(&pending, true).is_err());
        assert!(task.request_completion(context(&Token::default())).is_err());
        Ok(pending)
    })?;
    let reader = History::read_only(store.path())?;
    assert!(matches!(
        reader.permission_revocation(&pending)?,
        Some((PermissionRevocation::Disconnected, _))
    ));
    assert!(reader.stop_hook_run("run")?.is_none());
    assert_eq!(fs::read_to_string(&target)?, "original");
    Ok(())
}

#[test]
fn audit_failure_before_and_after_real_write_never_acknowledges_or_replays() -> Test {
    for before in [true, false] {
        let root = tempfile::tempdir()?;
        let store = root.path().join("store");
        let work = root.path().join("工作区");
        fs::create_dir(&work)?;
        let target = work.join("记录.txt");
        fs::write(&target, b"before")?;
        run_headless(&store, |host| {
            let mut task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
            let db = rusqlite::Connection::open(store.join("history.sqlite3")).expect("fixture");
            let trigger = if before {
                "CREATE TRIGGER fail_effect BEFORE INSERT ON native_effects BEGIN SELECT RAISE(ABORT,'injected intent failure'); END;"
            } else {
                "CREATE TRIGGER fail_effect BEFORE UPDATE OF completed_at_ms ON native_effects BEGIN SELECT RAISE(ABORT,'injected completion failure'); END;"
            };
            db.execute_batch(trigger).expect("inject");
            let call = || ToolCall::Write {
                path: "记录.txt".into(),
                bytes: b"after".to_vec(),
            };
            let error = if before {
                "injected intent failure"
            } else {
                "injected completion failure"
            };
            assert!(
                task.call(call(), Token::default())
                    .is_err_and(|err| err.to_string().contains(error))
            );
            db.execute_batch("DROP TRIGGER fail_effect")
                .expect("clear injection");
            assert!(task.call(call(), Token::default()).is_err());
            assert!(task.request_completion(context(&Token::default())).is_err());
            Ok(())
        })?;
        let observer = History::read_only(&store)?;
        let unresolved = observer.unconfirmed_native_snapshot("session", "task")?;
        let audit = observer.unconfirmed_native_effect("session", "task")?;
        if before {
            assert!(audit.is_none());
            assert_eq!(fs::read(&target)?, b"before");
            assert!(unresolved.is_none());
        } else {
            let intent = audit.as_ref().ok_or("missing write audit")?;
            assert!(unresolved.as_ref() == Some(&intent.snapshot_id));
            assert_eq!(intent.operation, "write_file");
            assert_eq!(intent.call_id, "run:1");
            assert_eq!(intent.turn_id, "turn");
            assert!(intent.approval_id.is_none());
            assert_eq!(fs::read(&target)?, b"after");
            assert_eq!(
                observer.execution_state("run")?,
                Some(TaskState::Recovering)
            );
            let original = observer
                .snapshot(unresolved.as_deref().ok_or("missing effect")?)?
                .ok_or("missing snapshot")?;
            assert_eq!(
                original.files[0].content,
                StoredBytes::Inline(b"before".to_vec())
            );
        }
        fs::write(&target, b"manual reconciliation")?;
        run_headless(&store, |host| {
            assert_eq!(host.state("run")?, Some(TaskState::Recovering));
            assert!(
                host.start_sandbox_task(&work, id(), checks(), HookLimits::default())
                    .is_err()
            );
            Ok(())
        })?;
        assert!(observer.unconfirmed_native_effect("session", "task")? == audit);
        assert!(observer.unconfirmed_native_snapshot("session", "task")? == unresolved);
        assert!(observer.stop_hook_run("run")?.is_none());
        assert_eq!(fs::read(&target)?, b"manual reconciliation");
    }
    Ok(())
}
