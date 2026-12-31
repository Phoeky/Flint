use super::{
    AgentMode, History, NativeToolError, NativeToolResult, PermissionRequestState, TestResult,
    context, fs, tools,
};
use flint_storage::StoredBytes;
use rusqlite::Connection;
use std::path::Path;

// Exercise the native boundary without a RunningTask or its in-memory dispatch guard.
// Only the completion commit fails: the write and the original snapshot are real.
fn interrupt_write(work: &Path, store: &Path) -> TestResult<Connection> {
    let mut writer = tools(work, store)?;
    let file = work.join("记录.txt");
    fs::write(&file, b"before")?;
    let db = Connection::open(store.join("history.sqlite3"))?;
    db.execute_batch(
        "CREATE TRIGGER interrupt BEFORE UPDATE OF completed_at_ms ON native_effects
         BEGIN SELECT RAISE(ABORT,'injected completion failure'); END;",
    )?;
    let ctx = context(AgentMode::SandboxAuto, false, None, 120);
    let result = writer.write_file(&ctx, Path::new("记录.txt"), b"after\r\n");
    assert!(result.is_err_and(|err| err.to_string().contains("injected completion failure")));
    db.execute_batch("DROP TRIGGER interrupt")?;
    assert_eq!(fs::read(file)?, b"after\r\n");
    Ok(db)
}

fn audit_counts(db: &Connection) -> rusqlite::Result<(u32, u32, u32)> {
    db.query_row(
        "SELECT (SELECT count(*) FROM snapshots), (SELECT count(*) FROM permission_requests),
                (SELECT count(*) FROM native_effects)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}

#[test]
fn stale_second_patch_hunk_leaves_bytes_and_audit_untouched() -> TestResult {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let file = work.path().join("记录.txt");
    let original = "头\r\n一\n二\r\n三\r\n四 \n五\r\n六\n七";
    fs::write(&file, original)?;
    let mut native = tools(work.path(), store.path())?;
    let ctx = context(AgentMode::SandboxAuto, false, None, 100);
    let db = Connection::open(store.path().join("history.sqlite3"))?;
    let patch = "@@ -1 +1,2 @@\n-头\n+首\n+插入\n@@ -4,2 +5,2 @@\n 三\n-四\n+肆";
    let error = native
        .apply_patch(&ctx, Path::new("记录.txt"), patch)
        .expect_err("trailing space differs");
    let message = error.to_string();
    for detail in [
        "hunk #2",
        "target line 5",
        "expected first line \"三\"",
        "target lines 3-7",
    ] {
        assert!(message.contains(detail), "{message}");
    }
    assert_eq!(fs::read(&file)?, original.as_bytes());
    assert_eq!(audit_counts(&db)?, (0, 0, 0));

    let NativeToolResult::Completed {
        snapshot_id: Some(id),
        ..
    } = native.apply_patch(
        &ctx,
        Path::new("记录.txt"),
        &patch.replace("-四\n", "-四 \n"),
    )?
    else {
        return Err("missing patch snapshot".into());
    };
    let snapshot = History::read_only(store.path())?
        .snapshot(&id)?
        .ok_or("snapshot missing")?;
    assert_eq!(
        snapshot.files[0].content,
        StoredBytes::Inline(original.as_bytes().to_vec())
    );
    assert_eq!(audit_counts(&db)?, (1, 0, 1));
    assert_eq!(
        fs::read(file)?,
        "首\r\n插入\r\n一\n二\r\n三\r\n肆\n五\r\n六\n七".as_bytes()
    );
    Ok(())
}

#[test]
fn patch_snapshot_failure_blocks_the_entire_edit() -> TestResult {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let file = work.path().join("原稿.txt");
    let original = "第一行\r\n保留\n末行";
    fs::write(&file, original)?;
    let mut native = tools(work.path(), store.path())?;
    let db = Connection::open(store.path().join("history.sqlite3"))?;
    db.execute_batch(
        "CREATE TRIGGER reject_snapshot BEFORE INSERT ON snapshots
         BEGIN SELECT RAISE(ABORT,'snapshot unavailable'); END;",
    )?;
    let ctx = context(AgentMode::SandboxAuto, false, None, 100);
    let patch = "@@ -1 +1 @@\n-第一行\n+首行\n@@ -3 +3 @@\n-末行\n+尾行";
    let error = native
        .apply_patch(&ctx, Path::new("原稿.txt"), patch)
        .expect_err("snapshot required");
    assert!(error.to_string().contains("snapshot unavailable"));
    assert_eq!(fs::read(&file)?, original.as_bytes());
    assert_eq!(audit_counts(&db)?, (0, 0, 0));
    Ok(())
}

#[test]
fn unconfirmed_write_blocks_new_snapshots_and_prompts_even_after_reopen() -> TestResult {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let db = interrupt_write(work.path(), store.path())?;
    let reader = History::read_only(store.path())?;
    let id = reader
        .unconfirmed_native_snapshot("session-1", "task-1")?
        .ok_or("missing intent")?;
    let original = reader.snapshot(&id)?.ok_or("missing original snapshot")?;
    assert_eq!(
        original.files[0].content,
        StoredBytes::Inline(b"before".to_vec())
    );
    assert_eq!(audit_counts(&db)?, (1, 0, 1));

    let mut native = tools(work.path(), store.path())?;
    let file = Path::new("记录.txt");
    let mut ctx = context(AgentMode::SandboxAuto, false, None, 130);
    ctx.call_id = "new-write";
    let write = native.write_file(&ctx, Path::new("新增.txt"), b"unexpected");
    let after_write = audit_counts(&db)?;
    ctx.turn_id = "turn-2";
    ctx.call_id = "new-patch";
    let patch = native.apply_patch(&ctx, file, "@@ -1,1 +1,1 @@\n-after\n+unexpected");
    let after_patch = audit_counts(&db)?;
    ctx.call_id = "new-delete";
    let delete = native.delete_file(&ctx, file);
    let after_delete = audit_counts(&db)?;

    assert!(!work.path().join("新增.txt").try_exists()?);
    assert_eq!(fs::read(work.path().join(file))?, b"after\r\n");
    assert!(
        reader
            .unconfirmed_native_snapshot(ctx.session_id, ctx.task_id)?
            .as_ref()
            == Some(&id)
    );
    assert!(reader.snapshot(&id)?.as_ref() == Some(&original));
    assert_eq!(
        [after_write, after_patch, after_delete],
        [(1, 0, 1); 3],
        "(snapshots, requests, effects) after write, patch and delete"
    );
    for result in [write, patch, delete] {
        assert!(matches!(
            result,
            Err(NativeToolError::ReconciliationRequired)
        ));
    }
    Ok(())
}

#[test]
fn unconfirmed_write_does_not_consume_an_existing_delete_grant() -> TestResult {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let file = work.path().join("独立.txt");
    fs::write(&file, b"keep")?;
    let mut native = tools(work.path(), store.path())?;
    let mut ctx = context(AgentMode::SandboxAuto, false, None, 100);
    ctx.call_id = "approved-delete";
    let NativeToolResult::AwaitingApproval { request, .. } =
        native.delete_file(&ctx, Path::new("独立.txt"))?
    else {
        return Err("expected approval".into());
    };
    let mut history = History::open(store.path())?;
    let id = &request.request_id;
    assert!(history.reply_permission_request(id, ctx.session_id, ctx.task_id, true, 110)?);
    let approved = history.permission_request(id)?.ok_or("missing grant")?;
    assert_eq!(approved.state, PermissionRequestState::Approved);

    // The original NativeTools connection must see another writer's committed intent.
    let db = interrupt_write(work.path(), store.path())?;
    ctx.approval_request_id = Some(id);
    ctx.now_ms = 130;
    assert!(matches!(
        native.delete_file(&ctx, Path::new("独立.txt")),
        Err(NativeToolError::ReconciliationRequired)
    ));
    assert_eq!(fs::read(file)?, b"keep");
    let current = history.permission_request(id)?.ok_or("lost grant")?;
    assert_eq!(
        (current.state, audit_counts(&db)?),
        (PermissionRequestState::Approved, (1, 1, 1))
    );
    assert!(current == approved);
    assert!(history.permission_revocation(id)?.is_none());
    Ok(())
}

#[test]
fn unconfirmed_write_allows_local_reads_and_unrelated_mutations() -> TestResult {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let db = interrupt_write(work.path(), store.path())?;
    let mut native = tools(work.path(), store.path())?;
    let mut ctx = context(AgentMode::SandboxAuto, false, None, 130);
    ctx.call_id = "inspect";
    let read = native.read_file(&ctx, Path::new("记录.txt"), 0, 64)?;
    assert!(
        matches!(read, NativeToolResult::Completed { output, snapshot_id: None } if output == "after\r\n")
    );
    for (session, task, name) in [
        ("session-1", "task-2", "other-task"),
        ("session-2", "task-1", "other-session"),
    ] {
        ctx.session_id = session;
        ctx.task_id = task;
        ctx.call_id = "call-1";
        let result = native.write_file(&ctx, Path::new(name), b"independent")?;
        assert!(matches!(
            result,
            NativeToolResult::Completed {
                snapshot_id: Some(_),
                ..
            }
        ));
        assert_eq!(fs::read(work.path().join(name))?, b"independent");
    }
    let reader = History::read_only(store.path())?;
    assert!(
        reader
            .unconfirmed_native_snapshot("session-1", "task-1")?
            .is_some()
    );
    assert_eq!(audit_counts(&db)?, (3, 0, 3));
    Ok(())
}

#[test]
fn unavailable_journal_fails_closed_before_snapshot_or_approval() -> TestResult {
    let work = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let file = work.path().join("original");
    fs::write(&file, b"keep")?;
    let mut native = tools(work.path(), store.path())?;
    let db = Connection::open(store.path().join("history.sqlite3"))?;
    db.execute_batch("ALTER TABLE native_effects RENAME TO unavailable")?;
    let ctx = context(AgentMode::SandboxAuto, false, None, 100);
    for result in [
        native.write_file(&ctx, Path::new("original"), b"unexpected"),
        native.apply_patch(
            &ctx,
            Path::new("original"),
            "@@ -1,1 +1,1 @@\n-keep\n+unexpected",
        ),
        native.delete_file(&ctx, Path::new("original")),
    ] {
        assert!(matches!(result, Err(NativeToolError::History(_))));
    }
    ctx.cancellation.cancel();
    assert!(matches!(
        native.delete_file(&ctx, Path::new("original")),
        Err(NativeToolError::Cancelled)
    ));
    db.execute_batch("ALTER TABLE unavailable RENAME TO native_effects")?;
    assert_eq!(audit_counts(&db)?, (0, 0, 0));
    assert_eq!(fs::read(file)?, b"keep");
    Ok(())
}
