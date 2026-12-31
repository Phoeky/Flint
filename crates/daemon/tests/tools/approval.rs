use super::{Outcome, Test, Token, checks, context, delete, id};
use flint_core::{HookLimits, PermissionReason};
use flint_daemon::{
    ApprovalPort, ApprovalPrompt, ExecutionError, RunningTask, ToolCall, run_headless,
};
use flint_protocol::{BackendControl, TaskState};
use flint_storage::{History, PermissionRequestState, PermissionRevocation, StoredBytes};
use std::{fs, path::Path, sync::mpsc::sync_channel, thread, time::Duration};

const WATCHDOG: Duration = Duration::from_secs(5);

fn with_task(
    test: impl FnOnce(RunningTask<'_>, &Path, &Path) -> Result<(), ExecutionError> + Send,
) -> Test {
    let root = tempfile::tempdir()?;
    let work = root.path().join("工作区");
    let store = root.path().join("历史");
    fs::create_dir(&work)?;
    let target = work.join("记录.txt");
    fs::write(&target, b"original")?;
    run_headless(&store, |host| {
        let task = host.start_sandbox_task(&work, id(), checks(), HookLimits::default())?;
        test(task, &store, &target)
    })?;
    Ok(())
}

fn reply(prompt: &ApprovalPrompt, approved: bool) -> BackendControl {
    BackendControl::Reply {
        task_id: prompt.request().task_id.to_owned(),
        request_id: prompt.request().request_id.to_owned(),
        approved,
    }
}

fn assert_rejected(result: Outcome) {
    assert!(matches!(
        result,
        Outcome::Denied {
            reason: PermissionReason::ApprovalRejected
        }
    ));
}

#[test]
fn exact_reply_round_trip_uses_durable_ticket_and_frozen_target() -> Test {
    with_task(|mut task, store, target| {
        let (port, inbox) = ApprovalPort::channel();
        let read = ToolCall::Read {
            path: "记录.txt".into(),
            offset: 0,
            max_bytes: 20,
        };
        assert!(
            matches!(task.call_with_approval(read, Token::default(), Some(&port))?,
            Outcome::Completed {output,..} if output == "original")
        );
        assert!(inbox.try_recv().is_err());
        thread::scope(|scope| {
            let controller = scope.spawn(move || {
                let history = History::read_only(store).expect("observer");
                for approved in [false, true] {
                    let prompt = inbox.recv_timeout(WATCHDOG).expect("approval prompt");
                    let ticket = prompt.request();
                    assert_eq!(ticket.task_id, "task");
                    assert_eq!(ticket.operation, "delete_file");
                    assert_eq!(
                        ticket.target,
                        fs::canonicalize(target)
                            .expect("file")
                            .display()
                            .to_string()
                    );
                    assert_eq!(ticket.state, PermissionRequestState::Pending);
                    assert!(
                        history
                            .permission_request(&ticket.request_id)
                            .expect("query")
                            .as_ref()
                            == Some(ticket)
                    );
                    assert_eq!(
                        history.execution_state("run").expect("state"),
                        Some(TaskState::AwaitingApproval)
                    );
                    let decision = reply(&prompt, approved);
                    prompt.submit(decision).expect("reply delivery");
                }
            });
            assert_rejected(task.call_with_approval(delete(), Token::default(), Some(&port))?);
            assert_eq!(fs::read(target)?, b"original");
            let result = task.call_with_approval(delete(), Token::default(), Some(&port))?;
            controller.join().expect("controller");
            let Outcome::Completed {
                snapshot_id: Some(snapshot),
                ..
            } = result
            else {
                panic!("expected approved delete")
            };
            let history = History::read_only(store)?;
            assert_eq!(
                history.snapshot(&snapshot)?.expect("snapshot").files[0].content,
                StoredBytes::Inline(b"original".to_vec())
            );
            assert!(!target.exists());
            assert_eq!(
                task.request_completion(context(&Token::default()))?.state,
                TaskState::Completed
            );
            Ok(())
        })
    })
}

#[test]
fn silent_controller_is_polled_until_expiry_or_cancellation_without_a_reply() -> Test {
    with_task(|mut task, store, target| {
        let history = History::read_only(store)?;
        for reason in [
            PermissionRevocation::Expired,
            PermissionRevocation::Cancelled,
        ] {
            let (port, inbox) = ApprovalPort::channel();
            let (finished, wait_for_worker) = sync_channel(1);
            let token = Token::default();
            let stop = token.clone();
            let ticket = thread::scope(|scope| -> Result<_, ExecutionError> {
                let controller = scope.spawn(move || {
                    let prompt = inbox.recv_timeout(WATCHDOG).expect("prompt");
                    let id = prompt.request().request_id.to_owned();
                    if reason == PermissionRevocation::Expired {
                        // Change only this isolated ticket after publication, not the
                        // worker clock, production deadline, or the poll cadence.
                        let db = rusqlite::Connection::open(store.join("history.sqlite3")).expect("fixture");
                        assert_eq!(db.execute("UPDATE permission_requests SET created_at_ms=1,expires_at_ms=2 WHERE request_id=?1", [&id]).expect("backdate"), 1);
                    } else {
                        stop.cancel();
                    }
                    // Keep the return path alive. Only an actual idle tick can finish.
                    wait_for_worker.recv_timeout(WATCHDOG).expect("idle revocation");
                    let late = reply(&prompt, true);
                    assert!(prompt.submit(late).is_err());
                    id
                });
                assert_rejected(task.call_with_approval(delete(), token, Some(&port))?);
                finished.try_send(()).expect("notify");
                Ok(controller.join().expect("controller"))
            })?;
            let denied = history.permission_request(&ticket)?.expect("ticket");
            assert_eq!(denied.state, PermissionRequestState::Denied);
            assert!(denied.consumed_at_ms.is_none());
            assert_eq!(
                history.permission_revocation(&ticket)?,
                Some((reason, denied.resolved_at_ms.expect("time")))
            );
            assert_eq!(history.execution_state("run")?, Some(TaskState::Running));
            assert!(task.reply(&ticket, true).is_err());
            assert_eq!(fs::read(target)?, b"original");
        }
        Ok(())
    })
}

#[test]
fn absent_closed_and_abandoned_controllers_revoke_before_worker_exit() -> Test {
    with_task(|mut task, store, target| {
        assert_rejected(task.call_with_approval(delete(), Token::default(), None)?);
        let (closed, inbox) = ApprovalPort::channel();
        drop(inbox);
        assert_rejected(task.call_with_approval(delete(), Token::default(), Some(&closed))?);
        let (live, inbox) = ApprovalPort::channel();
        thread::scope(|scope| -> Result<(), ExecutionError> {
            let controller = scope.spawn(move || {
                drop(inbox.recv_timeout(WATCHDOG).expect("prompt"));
                inbox
            });
            assert_rejected(task.call_with_approval(delete(), Token::default(), Some(&live))?);
            drop(controller.join().expect("controller"));
            Ok(())
        })?;
        let db = rusqlite::Connection::open(store.join("history.sqlite3")).expect("fixture");
        let revoked: i64 = db
            .query_row(
                "SELECT count(*) FROM permission_requests WHERE state='denied'
            AND consumed_at_ms IS NULL AND revocation_reason='disconnected'",
                [],
                |row| row.get(0),
            )
            .expect("audit");
        assert_eq!(revoked, 3);
        assert_eq!(
            History::read_only(store)?.execution_state("run")?,
            Some(TaskState::Running)
        );
        assert_eq!(fs::read(target)?, b"original");
        Ok(())
    })
}

#[test]
fn wrong_task_stale_request_and_non_reply_cannot_grant_a_delete() -> Test {
    with_task(|mut task, store, target| {
        let history = History::read_only(store)?;
        let (port, inbox) = ApprovalPort::channel();
        thread::scope(|scope| {
            let controller = scope.spawn(move || {
                let mut ids = Vec::new();
                for n in 0..3 {
                    let prompt = inbox.recv_timeout(WATCHDOG).expect("prompt");
                    ids.push(prompt.request().request_id.to_owned());
                    let command = match n {
                        0 => BackendControl::Reply {
                            task_id: "other".into(),
                            request_id: ids[0].to_owned(),
                            approved: true,
                        },
                        1 => BackendControl::Reply {
                            task_id: "task".into(),
                            request_id: ids[0].to_owned(),
                            approved: true,
                        },
                        _ => BackendControl::Resume {
                            task_id: "task".into(),
                            checkpoint_id: "not-a-reply".into(),
                        },
                    };
                    prompt.submit(command).expect("delivery");
                }
                ids
            });
            for _ in 0..3 {
                assert_rejected(task.call_with_approval(
                    delete(),
                    Token::default(),
                    Some(&port),
                )?);
                assert_eq!(fs::read(target)?, b"original");
            }
            for id in controller.join().expect("controller") {
                assert!(matches!(
                    history.permission_revocation(&id)?,
                    Some((PermissionRevocation::Invalidated, _))
                ));
                assert!(task.reply(&id, true).is_err());
            }
            Ok(())
        })
    })
}

#[test]
fn full_inbox_rejects_second_owner_without_waiting_or_replacing_first_prompt() {
    let (port, inbox) = ApprovalPort::channel();
    let (done, completed) = sync_channel(2);
    thread::scope(|scope| {
        // Neither owner can consume the other's response. Leave the first
        // prompt queued until the other owner reports a durable rejection.
        let inbox = inbox;
        for _ in 0..2 {
            let port = &port;
            let done = done.clone();
            scope.spawn(move || {
                with_task(|mut task, store, target| {
                    assert_rejected(task.call_with_approval(
                        delete(),
                        Token::default(),
                        Some(port),
                    )?);
                    let db =
                        rusqlite::Connection::open(store.join("history.sqlite3")).expect("fixture");
                    let invalidated: bool = db
                        .query_row(
                            "SELECT revocation_reason IS 'invalidated' FROM permission_requests
                         WHERE state='denied' AND consumed_at_ms IS NULL",
                            [],
                            |row| row.get(0),
                        )
                        .expect("audit");
                    assert_eq!(fs::read(target)?, b"original");
                    done.try_send(invalidated).expect("report");
                    Ok(())
                })
                .expect("worker");
            });
        }
        drop(done);
        assert!(
            completed
                .recv_timeout(WATCHDOG)
                .expect("queue must not block worker")
        );
        let prompt = inbox.recv_timeout(WATCHDOG).expect("first prompt");
        let deny = reply(&prompt, false);
        prompt.submit(deny).expect("first reply");
        assert!(!completed.recv_timeout(WATCHDOG).expect("first owner"));
        assert!(inbox.try_recv().is_err());
    });
}

#[test]
fn failed_reply_audit_prevents_dispatch_and_fallback_to_manual_approval() -> Test {
    with_task(|mut task, store, target| {
        let db = rusqlite::Connection::open(store.join("history.sqlite3")).expect("fixture");
        db.execute_batch(
            "CREATE TRIGGER fail_reply BEFORE UPDATE ON permission_requests
            WHEN NEW.state='approved' BEGIN SELECT RAISE(ABORT,'injected reply failure'); END;",
        )
        .expect("inject");
        let (port, inbox) = ApprovalPort::channel();
        let ticket = thread::scope(|scope| {
            let controller = scope.spawn(move || {
                let prompt = inbox.recv_timeout(WATCHDOG).expect("prompt");
                let id = prompt.request().request_id.to_owned();
                let grant = reply(&prompt, true);
                prompt.submit(grant).expect("reply");
                id
            });
            let result = task.call_with_approval(delete(), Token::default(), Some(&port));
            assert!(
                result.is_err_and(|error| error.to_string().contains("injected reply failure"))
            );
            controller.join().expect("controller")
        });
        db.execute_batch("DROP TRIGGER fail_reply")
            .expect("clear injection");
        let reader = History::read_only(store)?;
        assert_eq!(
            reader.permission_request(&ticket)?.expect("ticket").state,
            PermissionRequestState::Pending
        );
        assert!(task.reply(&ticket, true).is_err());
        assert!(
            task.call_with_approval(delete(), Token::default(), None)
                .is_err()
        );
        assert!(task.request_completion(context(&Token::default())).is_err());
        assert!(reader.stop_hook_run("run")?.is_none());
        assert_eq!(fs::read(target)?, b"original");
        Ok(())
    })
}
