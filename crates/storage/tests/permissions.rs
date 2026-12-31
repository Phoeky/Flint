use flint_storage::{History, PermissionRequestRecord, PermissionRequestState};
use std::error::Error;

type Result = std::result::Result<(), Box<dyn Error>>;

fn request(request_id: &str, fingerprint: [u8; 32]) -> PermissionRequestRecord {
    PermissionRequestRecord {
        request_id: request_id.into(),
        session_id: "session-1".into(),
        task_id: "task-1".into(),
        turn_id: "turn-1".into(),
        operation_fingerprint: fingerprint,
        operation: "apply_patch".into(),
        target: "/workspace/src/lib.rs".into(),
        arguments: vec!["replace 12 lines".into()],
        impact: "workspace file change".into(),
        risk: "reversible after snapshot".into(),
        created_at_ms: 100,
        expires_at_ms: 200,
        state: PermissionRequestState::Pending,
        resolved_at_ms: None,
        consumed_at_ms: None,
    }
}

#[test]
fn reply_and_consumption_are_persisted_and_one_shot() -> Result {
    let temp = tempfile::tempdir()?;
    let ticket = request("approval-1", [9; 32]);
    {
        let mut history = History::open(temp.path())?;
        assert_eq!(history.register_permission_request(&ticket)?, ticket);
        assert!(!history.reply_permission_request(
            "approval-1",
            "wrong-session",
            "task-1",
            true,
            150
        )?);
    }

    let mut history = History::open(temp.path())?;
    let mut separate_connection = History::open(temp.path())?;
    assert_eq!(
        history.permission_request("approval-1")?,
        Some(ticket.clone())
    );
    assert!(history.reply_permission_request("approval-1", "session-1", "task-1", true, 150)?);
    assert!(!history.reply_permission_request("approval-1", "session-1", "task-1", false, 160)?);
    assert!(!separate_connection.consume_permission_request(
        "approval-1",
        "session-1",
        "task-1",
        [8; 32],
        170
    )?);
    assert!(history.consume_permission_request(
        "approval-1",
        "session-1",
        "task-1",
        [9; 32],
        170
    )?);
    assert!(!separate_connection.consume_permission_request(
        "approval-1",
        "session-1",
        "task-1",
        [9; 32],
        180
    )?);
    let stored = history
        .permission_request("approval-1")?
        .ok_or("missing approval request")?;
    assert_eq!(stored.state, PermissionRequestState::Consumed);
    assert_eq!(stored.resolved_at_ms, Some(150));
    assert_eq!(stored.consumed_at_ms, Some(170));
    Ok(())
}

#[test]
fn request_ids_cannot_be_rebound_and_expired_requests_cannot_be_approved() -> Result {
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    let ticket = request("approval-2", [1; 32]);
    history.register_permission_request(&ticket)?;
    assert!(
        history
            .register_permission_request(&request("approval-2", [2; 32]))
            .is_err()
    );
    assert!(!history.reply_permission_request("approval-2", "session-1", "task-1", true, 200)?);
    assert_eq!(
        history
            .permission_request("approval-2")?
            .ok_or("missing request")?
            .state,
        PermissionRequestState::Pending
    );
    Ok(())
}

#[test]
fn v7_migration_preserves_tickets_and_recovery_revokes_only_live_execution_grants() -> Result {
    use flint_storage::PermissionRevocation;
    let temp = tempfile::tempdir()?;
    let mut history = History::open(temp.path())?;
    history.start_execution("session-1", "task-1", "turn-1", "run", 90)?;
    for id in ["pending", "approved", "consumed", "denied", "unrelated"] {
        let mut ticket = request(id, [5; 32]);
        if id == "unrelated" {
            ticket.task_id = "task-2".into();
        }
        history.register_permission_request(&ticket)?;
        if matches!(id, "approved" | "consumed" | "denied") {
            assert!(history.reply_permission_request(
                id,
                "session-1",
                "task-1",
                id != "denied",
                120
            )?);
        }
    }
    assert!(history.consume_permission_request("consumed", "session-1", "task-1", [5; 32], 130)?);
    drop(history);
    let db = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    db.execute_batch(
        "DROP TABLE session_events; DROP TABLE ask_requests; DROP TABLE native_effects;
         ALTER TABLE permission_requests DROP COLUMN revocation_reason;
        ALTER TABLE permission_requests DROP COLUMN revoked_at_ms; PRAGMA user_version=7;",
    )?;
    drop(db);
    let old = History::read_only(temp.path())?;
    assert_eq!(old.schema_version(), 7);
    assert_eq!(old.permission_revocation("denied")?, None);
    let before = old
        .permission_request("approved")?
        .ok_or("missing approval")?;
    drop(old);
    let mut history = History::open(temp.path())?;
    assert_eq!(history.schema_version(), 11);
    assert_eq!(history.permission_request("approved")?, Some(before));
    assert_eq!(history.recover_incomplete_stop_hook_runs(140)?, 0);
    assert_eq!(history.recover_incomplete_stop_hook_runs(145)?, 0);
    for id in ["pending", "approved"] {
        let ticket = history
            .permission_request(id)?
            .ok_or("missing revoked ticket")?;
        assert_eq!(ticket.state, PermissionRequestState::Denied);
        assert_eq!(
            ticket.resolved_at_ms,
            Some(if id == "approved" { 120 } else { 140 })
        );
        assert_eq!(
            history.permission_revocation(id)?,
            Some((PermissionRevocation::Interrupted, 140))
        );
        assert!(!history.consume_permission_request(id, "session-1", "task-1", [5; 32], 155)?);
    }
    for (id, state) in [
        ("consumed", PermissionRequestState::Consumed),
        ("denied", PermissionRequestState::Denied),
        ("unrelated", PermissionRequestState::Pending),
    ] {
        assert_eq!(
            history
                .permission_request(id)?
                .ok_or("missing ticket")?
                .state,
            state
        );
        assert_eq!(history.permission_revocation(id)?, None);
    }
    Ok(())
}

#[test]
fn stale_preflight_cannot_commit_a_snapshot_prompt_or_consumption() -> Result {
    for (grant, prompt) in [
        ("delete_file", "apply_patch"),
        ("apply_patch", "write_file"),
        ("write_file", "delete_file"),
    ] {
        check_stale_preflight(grant, prompt)?;
    }
    Ok(())
}

fn check_stale_preflight(grant_op: &str, prompt_op: &str) -> Result {
    use flint_storage::{SnapshotFile, SnapshotRecord, StoredBytes};
    let root = tempfile::tempdir()?;
    let file = root.path().join("file");
    std::fs::write(&file, b"original")?;
    let mut first = History::open(root.path())?;
    let mut second = History::open(root.path())?;
    let mut snapshot = SnapshotRecord {
        snapshot_id: "original".into(),
        session_id: "session-1".into(),
        task_id: "task-1".into(),
        turn_id: "turn-1".into(),
        operation_fingerprint: [1; 32],
        created_at_ms: 90,
        files: vec![SnapshotFile {
            path: std::fs::canonicalize(&file)?.display().to_string(),
            existed: true,
            read_only: false,
            content: StoredBytes::Inline(b"original".to_vec()),
        }],
    };
    let batch = first.begin()?;
    batch.add_snapshot(&snapshot)?;
    batch.commit()?;
    let mut grant = request("approved", [2; 32]);
    grant.operation = grant_op.into();
    second.register_permission_request(&grant)?;
    assert!(second.reply_permission_request("approved", "session-1", "task-1", true, 110)?);
    let approved = second
        .permission_request("approved")?
        .ok_or("missing grant")?;

    // Schedule the interleaving deterministically: one worker has already passed
    // preflight when the other commits an intent and starts its file IO.
    assert!(
        second
            .unconfirmed_native_snapshot("session-1", "task-1")?
            .is_none()
    );
    let effect = first.begin_native_effect("original", "call-1", "write_file", None)?;
    snapshot.snapshot_id = "later".into();
    snapshot.turn_id = "turn-2".into();
    let batch = second.begin()?;
    let saved = batch.add_snapshot(&snapshot);
    batch.commit()?;
    let mut prompt = request("later", [3; 32]);
    prompt.operation = prompt_op.into();
    let registered = second.register_permission_request(&prompt);
    let consumed =
        second.consume_permission_request("approved", "session-1", "task-1", [2; 32], 120)?;
    assert_eq!(
        (saved.is_ok(), registered.is_ok(), consumed),
        (false, false, false),
        "stale writes: snapshot, registration, consumption"
    );
    assert!(first.snapshot("later")?.is_none());
    assert!(first.permission_request("later")?.is_none());
    assert!(first.permission_request("approved")?.as_ref() == Some(&approved));

    // These checks must not block approved reads or other owners' mutations.
    for (id, session, task, operation) in [
        ("read", "session-1", "task-1", "read_file"),
        ("other-task", "session-1", "task-2", grant_op),
        ("other-session", "session-2", "task-1", grant_op),
    ] {
        let mut other = request(id, [4; 32]);
        other.session_id = session.into();
        other.task_id = task.into();
        other.operation = operation.into();
        second.register_permission_request(&other)?;
        assert!(second.reply_permission_request(id, session, task, true, 121)?);
        assert!(second.consume_permission_request(id, session, task, [4; 32], 122)?);
    }

    // Only the original live owner may finish. Other connections then see that
    // normal approvals and snapshots are possible again without reopening.
    std::fs::write(&file, b"changed")?;
    effect.complete()?;
    snapshot.files[0].content = StoredBytes::Inline(std::fs::read(file)?);
    let batch = second.begin()?;
    batch.add_snapshot(&snapshot)?;
    batch.commit()?;
    second.register_permission_request(&prompt)?;
    assert!(second.consume_permission_request("approved", "session-1", "task-1", [2; 32], 130)?);
    Ok(())
}
