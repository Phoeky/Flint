use flint_protocol::{Confidence, ModelRole, Usage};
use flint_storage::{AskOutcome, AskState, History, HistoryError, UsageScope, UsageWrite};
use rusqlite::Connection;

type Test = Result<(), Box<dyn std::error::Error>>;

fn initial(id: &str) -> Usage {
    Usage {
        request_id: id.into(),
        provider: "fixture".into(),
        model: "model".into(),
        role: ModelRole::Planner,
        confidence: Confidence::Unknown,
        input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        uncached_tokens: None,
        context_used: None,
        context_limit: None,
        cost: None,
    }
}

fn reported(n: u32) -> Usage {
    Usage {
        output_tokens: Some(n),
        confidence: Confidence::Reported,
        ..initial("request")
    }
}

#[test]
fn reserve_before_streaming_and_publish_once_without_holding_a_writer_lock() -> Test {
    let dir = tempfile::tempdir()?;
    let mut db = History::open(dir.path())?;
    let mut other = History::open(dir.path())?;
    let start = initial("request");
    let mut writer = db.start_ask("session", "task", 1, "你好", &start, 100)?;
    let turns = other.page("session", None, 1)?;
    assert_eq!(turns[0].ask_state, Some(AskState::Streaming));
    assert_eq!(turns[0].user_text, "你好");
    assert!(turns[0].assistant_text.is_empty());
    assert_eq!(
        other.usage_page(UsageScope::Session("session"), None, 1)?[0].usage,
        start
    );
    assert!(
        other
            .start_ask("session", "task", 1, "冲突", &initial("other"), 101)
            .is_err()
    );
    assert!(matches!(
        other.start_ask("other", "task", 2, "冲突", &start, 101),
        Err(HistoryError::UsageIdentity)
    ));
    assert!(other.page("other", None, 1)?.is_empty());
    assert!(matches!(
        other
            .begin()?
            .upsert_usage("session", "task", 1, &reported(100)),
        Err(HistoryError::UsageIdentity)
    ));
    assert!(matches!(
        writer.record_usage(&initial("other")),
        Err(HistoryError::UsageIdentity)
    ));
    assert_eq!(writer.record_usage(&reported(2))?, UsageWrite::Updated);
    assert_eq!(writer.record_usage(&reported(2))?, UsageWrite::Duplicate);
    assert!(matches!(
        writer.record_usage(&reported(1)),
        Err(HistoryError::UsageRegressed("output_tokens"))
    ));
    assert_eq!(writer.record_usage(&reported(7))?, UsageWrite::Updated);
    writer.finish(AskOutcome::Answered("回答"), 110)?;
    other.recover_incomplete_stop_hook_runs(120)?;
    let turns = other.page("session", None, 1)?;
    assert_eq!(turns[0].ask_state, Some(AskState::Answered));
    assert_eq!(turns[0].assistant_text, "回答");
    let totals = other.usage_totals(UsageScope::Session("session"))?;
    assert_eq!(totals.request_count, 1);
    assert_eq!(totals.output_tokens, Some(7));
    assert_eq!(totals.input_tokens, None);
    assert!(matches!(
        other
            .begin()?
            .upsert_usage("session", "task", 1, &reported(8)),
        Err(HistoryError::UsageIdentity)
    ));
    Ok(())
}

#[test]
fn interruption_keeps_last_usage_and_blocks_both_stale_writer_and_replay() -> Test {
    let dir = tempfile::tempdir()?;
    let mut db = History::open(dir.path())?;
    let mut other = History::open(dir.path())?;
    let start = initial("request");
    let mut stale = db.start_ask("session", "task", 1, "问", &start, 1)?;
    stale.record_usage(&reported(5))?;
    other.recover_incomplete_stop_hook_runs(2)?;
    assert!(stale.record_usage(&reported(7)).is_err());
    assert!(stale.finish(AskOutcome::Answered("late"), 3).is_err());
    assert!(
        db.start_ask("session", "task", 2, "retry", &start, 4)
            .is_err()
    );
    let reader = History::read_only(dir.path())?;
    let turns = reader.page("session", None, 5)?;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].ask_state, Some(AskState::Interrupted));
    assert!(turns[0].assistant_text.is_empty());
    assert_eq!(
        reader.usage_totals(UsageScope::Task("task"))?.output_tokens,
        Some(5)
    );
    Ok(())
}

#[test]
fn failed_admission_and_failed_publication_are_atomic() -> Test {
    let dir = tempfile::tempdir()?;
    let mut db = History::open(dir.path())?;
    let sql = Connection::open(dir.path().join("history.sqlite3"))?;
    let start = initial("request");
    sql.execute_batch("CREATE TRIGGER block_insert BEFORE INSERT ON ask_requests BEGIN SELECT RAISE(IGNORE); END;")?;
    assert!(db.start_ask("s", "t", 1, "问", &start, 1).is_err());
    sql.execute_batch("DROP TRIGGER block_insert;")?;
    assert!(db.start_ask("s", "t", 1, "问", &start, u64::MAX).is_err());
    assert!(db.start_ask("s", "t", 1, "问", &reported(1), 1).is_err());
    assert!(db.page("s", None, 5)?.is_empty());
    assert_eq!(db.usage_totals(UsageScope::Session("s"))?.request_count, 0);
    let writer = db.start_ask("s", "t", 1, "问", &start, 1)?;
    sql.execute_batch("CREATE TRIGGER block_answer BEFORE UPDATE OF assistant_text ON turns BEGIN SELECT RAISE(ABORT,'blocked'); END;")?;
    assert!(writer.finish(AskOutcome::Answered("answer"), 2).is_err());
    assert_eq!(
        db.page("s", None, 1)?[0].ask_state,
        Some(AskState::Streaming)
    );
    db.disconnect_execution_approvals(3)?;
    let latest = db.page("s", None, 1)?;
    assert!(latest[0].assistant_text.is_empty());
    assert_eq!(latest[0].ask_state, Some(AskState::Interrupted));
    Ok(())
}

#[test]
fn version_nine_keeps_original_turns_and_billing_without_inventing_ask_states() -> Test {
    let dir = tempfile::tempdir()?;
    {
        let mut db = History::open(dir.path())?;
        let batch = db.begin()?;
        batch.add_turn("s", 1, "旧问题", "旧回答")?;
        batch.upsert_usage("s", "t", 1, &reported(9))?;
        batch.commit()?;
    }
    Connection::open(dir.path().join("history.sqlite3"))?.execute_batch(
        "DROP TABLE session_events; DROP TABLE ask_requests; PRAGMA user_version=9;",
    )?;
    let old = History::read_only(dir.path())?;
    assert_eq!(old.schema_version(), 9);
    let before = old.page("s", None, 10)?;
    assert_eq!(before[0].ask_state, None);
    drop(old);
    let mut db = History::open(dir.path())?;
    assert_eq!(db.schema_version(), 11);
    assert_eq!(db.page("s", None, 10)?, before);
    assert!(
        db.start_ask("s", "t", 2, "新问题", &initial("request"), 1)
            .is_err()
    );
    assert_eq!(
        db.usage_totals(UsageScope::Task("t"))?.output_tokens,
        Some(9)
    );
    db.start_ask("s", "t", 2, "新问题", &initial("new"), 2)?
        .finish(AskOutcome::Cancelled, 3)?;
    assert_eq!(db.page("s", Some(2), 1)?, before);
    assert_eq!(
        db.page("s", None, 1)?[0].ask_state,
        Some(AskState::Cancelled)
    );
    Ok(())
}

#[test]
fn image_publication_survives_reopen_and_respects_shared_snapshot_owners() -> Test {
    use flint_storage::{SnapshotFile, SnapshotRecord, TurnImage};
    let temp = tempfile::tempdir()?;
    let mut db = History::open(temp.path())?;
    db.init_desktop()?;
    for _ in 0..3 {
        db.create_chat()?;
    }
    // A valid WebP with a padded, ancillary metadata chunk. The large file
    // shares a physical Blob with the snapshot, the small file is image-only.
    let mut webp = vec![
        82, 73, 70, 70, 36, 0, 0, 0, 87, 69, 66, 80, 86, 80, 56, 32, 24, 0, 0, 0, 48, 1, 0, 157, 1,
        42, 1, 0, 1, 0, 1, 64, 38, 37, 164, 0, 3, 112, 0, 254, 253, 54, 104, 0,
    ];
    let small = TurnImage::new("image/webp", webp.clone())?;
    let small_hash = blake3::hash(&webp);
    webp.extend_from_slice(b"XMP ");
    webp.extend_from_slice(&5000_u32.to_le_bytes());
    webp.resize(webp.len() + 5000, b' ');
    let len = (webp.len() - 8) as u32;
    webp[4..8].copy_from_slice(&len.to_le_bytes());
    let big_hash = blake3::hash(&webp);
    let content = db.blobs().put_reader(webp.as_slice())?;
    let batch = db.begin()?;
    batch.add_snapshot(&SnapshotRecord {
        snapshot_id: "before".into(),
        session_id: "chat-3".into(),
        task_id: "t".into(),
        turn_id: "u".into(),
        operation_fingerprint: [0; 32],
        created_at_ms: 1,
        files: vec![SnapshotFile {
            path: temp.path().join("file").to_string_lossy().into_owned(),
            existed: true,
            read_only: false,
            content,
        }],
    })?;
    batch.commit()?;
    let images = [small, TurnImage::new("image/webp", webp)?];
    for session in ["chat-1", "chat-2"] {
        db.start_with_images(
            session,
            "task",
            "turn",
            ("测试", &images),
            &initial(session),
            1,
        )?
        .finish(AskOutcome::Answered("回答"), 2)?;
    }
    assert!(
        db.start_with_images(
            "chat-1",
            "task",
            "turn",
            ("重复", &images),
            &initial("another"),
            3
        )
        .is_err()
    );
    drop(db);
    let db = History::open(temp.path())?;
    db.init_desktop()?;
    db.delete_session(1)?;
    assert!(db.blobs().open_verified(small_hash).is_ok());
    db.delete_session(2)?;
    assert!(db.blobs().open_verified(small_hash).is_err());
    assert!(db.blobs().open_verified(big_hash).is_ok());
    db.delete_session(3)?;
    assert!(db.blobs().open_verified(big_hash).is_err());
    Ok(())
}
