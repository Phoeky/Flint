use flint_protocol::{Confidence, CostSnapshot, ModelRole, Usage};
use flint_storage::{
    Artifact, ArtifactKind, History, HistoryError, StoredText, UsageScope, UsageWrite,
};
use std::{error::Error, fs, io};

type Result = std::result::Result<(), Box<dyn Error>>;

fn usage(request_id: &str, output_tokens: u32, input_tokens: u32) -> Usage {
    let uncached_tokens = input_tokens - 5;
    Usage {
        request_id: request_id.into(),
        provider: "fixture-provider".into(),
        model: "fixture-model".into(),
        role: ModelRole::Executor,
        confidence: Confidence::Reported,
        input_tokens: Some(input_tokens),
        output_tokens: Some(output_tokens),
        reasoning_tokens: Some(1),
        cache_read_tokens: Some(3),
        cache_write_tokens: Some(2),
        uncached_tokens: Some(uncached_tokens),
        context_used: Some(input_tokens),
        context_limit: Some(100),
        cost: Some(CostSnapshot {
            confidence: Confidence::Estimated,
            source: "fixture".into(),
            price_version: "v1".into(),
            price_effective_from_ms: None,
            input_tier: None,
            input_price: Some("2".into()),
            output_price: Some("4".into()),
            cache_read_price: Some("0.5".into()),
            cache_write_price: Some("1".into()),
            currency: "USD".into(),
            display_currency: "CNY".into(),
            exchange_rate: "7".into(),
            multiplier: "1".into(),
            original_cost: Some("0.0000395".into()),
            display_cost: Some("0.0002765".into()),
        }),
    }
}

#[test]
fn pagination_limits_turns_not_joined_rows_and_never_opens_blob_bodies() -> Result {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("本地 历史");
    let mut db = History::open(&path)?;
    let inline = Artifact {
        call_id: "a".into(),
        kind: ArtifactKind::Tool,
        body: db
            .blobs()
            .put_text([Ok("中".repeat(1365)), Ok("x".into())])?,
    };
    let large = Artifact {
        call_id: "b".into(),
        kind: ArtifactKind::Diff,
        body: db.blobs().put_text([Ok("x".repeat(4097))])?,
    };
    let StoredText::External { hash, .. } = &large.body else {
        panic!("expected Blob")
    };
    let tx = db.begin()?;
    for number in 1..=4 {
        tx.add_turn("one", number, "问题", "回答")?;
    }
    tx.add_turn("two", 4, "其他", "会话")?;
    tx.add_artifact("one", 4, &large)?;
    tx.add_artifact("one", 4, &inline)?;
    tx.commit()?;
    drop(db);
    fs::rename(
        path.join("blobs").join(hash.to_hex().as_str()),
        path.join("detached"),
    )?;
    let mut db = History::read_only(&path)?;
    assert!(db.begin().is_err());
    assert!(db.blobs().put_text([Ok("not writable")]).is_err());
    let page = db.page("one", None, 2)?;
    assert_eq!(page.len(), 2);
    assert_eq!((page[0].number, page[1].number), (4, 3));
    assert_eq!(page[0].user_text, "问题");
    assert_eq!(page[0].assistant_text, "回答");
    assert_eq!(&page[0].artifacts[0], &inline);
    assert_eq!(&page[0].artifacts[1], &large);
    assert!(page[1].artifacts.is_empty());
    assert_eq!(
        db.blobs()
            .open_verified(*hash)
            .expect_err("missing body")
            .kind(),
        io::ErrorKind::NotFound
    );
    let older = db.page("one", Some(3), 2)?;
    assert_eq!((older[0].number, older[1].number), (2, 1));
    assert!(db.page("one", Some(1), 50)?.is_empty());
    assert!(db.page("two", None, 50)?[0].artifacts.is_empty());
    assert!(db.page("absent", None, 50)?.is_empty());
    for n in [0, 101] {
        assert!(matches!(
            db.page("one", None, n),
            Err(HistoryError::PageSize)
        ));
    }
    Ok(())
}

#[test]
fn independent_reader_only_sees_committed_batches() -> Result {
    let temp = tempfile::tempdir()?;
    let mut db = History::open(temp.path())?;
    let reader = History::read_only(temp.path())?;
    {
        let tx = db.begin()?;
        tx.add_turn("s", 1, "first", "not yet committed")?;
        assert!(reader.page("s", None, 50)?.is_empty());
        assert!(tx.add_turn("s", 1, "duplicate", "error").is_err());
    }
    assert!(reader.page("s", None, 50)?.is_empty());
    let tx = db.begin()?;
    tx.add_turn("s", 1, "first", "committed")?;
    tx.commit()?;
    assert_eq!(reader.page("s", None, 50)?[0].assistant_text, "committed");
    Ok(())
}

#[test]
fn do_not_downgrade_unknown_schema() -> Result {
    let temp = tempfile::tempdir()?;
    let db = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    db.execute_batch("PRAGMA user_version=12;")?;
    drop(db);
    assert!(matches!(
        History::open(temp.path()),
        Err(HistoryError::Version(12))
    ));
    assert!(matches!(
        History::read_only(temp.path()),
        Err(HistoryError::Version(12))
    ));
    Ok(())
}

#[test]
fn v3_history_migrates_snapshot_and_permission_catalogs() -> Result {
    let temp = tempfile::tempdir()?;
    {
        let db = History::open(temp.path())?;
        drop(db);
    }
    let connection = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    connection.execute_batch(
        "DROP TABLE session_events; DROP TABLE ask_requests; DROP TABLE native_effects;
         DROP TABLE task_executions;
         DROP INDEX stop_hook_checks_by_run_state;
         DROP INDEX stop_hook_runs_by_task_time;
         DROP TABLE stop_hook_checks;
         DROP TABLE stop_hook_runs;
         DROP INDEX snapshot_files_by_blob;
         DROP INDEX snapshots_by_task_time;
         DROP INDEX permission_requests_by_task_state;
         DROP TABLE permission_requests;
         DROP TABLE snapshot_files;
         DROP TABLE snapshots;
         PRAGMA user_version=3;",
    )?;
    drop(connection);

    let history = History::open(temp.path())?;
    assert!(history.snapshot("absent")?.is_none());
    drop(history);
    let connection = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    assert_eq!(version, 11);
    Ok(())
}

#[test]
fn v4_history_migrates_one_shot_approval_catalog() -> Result {
    let temp = tempfile::tempdir()?;
    let db = History::open(temp.path())?;
    drop(db);
    let connection = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    connection.execute_batch(
        "DROP TABLE session_events; DROP TABLE ask_requests; DROP TABLE native_effects;
         DROP TABLE task_executions;
         DROP INDEX stop_hook_checks_by_run_state;
         DROP INDEX stop_hook_runs_by_task_time;
         DROP TABLE stop_hook_checks;
         DROP TABLE stop_hook_runs;
         DROP INDEX permission_requests_by_task_state;
         DROP TABLE permission_requests;
         PRAGMA user_version=4;",
    )?;
    drop(connection);

    let history = History::open(temp.path())?;
    assert!(history.permission_request("absent")?.is_none());
    drop(history);
    let connection = rusqlite::Connection::open(temp.path().join("history.sqlite3"))?;
    let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    assert_eq!(version, 11);
    Ok(())
}

#[test]
fn rollback_blob_is_reclaimed_after_reopen() -> Result {
    let temp = tempfile::tempdir()?;
    let hash = {
        let mut db = History::open(temp.path())?;
        let body = db.blobs().put_text([Ok("x".repeat(4_097))])?;
        let hash = match &body {
            StoredText::External { hash, .. } => *hash,
            StoredText::Inline(_) => panic!("expected Blob"),
        };
        let tx = db.begin()?;
        tx.add_turn("s", 1, "user", "assistant")?;
        tx.add_artifact(
            "s",
            1,
            &Artifact {
                call_id: "tool".into(),
                kind: ArtifactKind::Tool,
                body,
            },
        )?;
        drop(tx);
        hash
    };
    let db = History::open(temp.path())?;
    assert!(db.page("s", None, 50)?.is_empty());
    assert!(db.blobs().open_verified(hash).is_err());
    assert_eq!(regular_files(&temp.path().join("blobs")), 0);
    Ok(())
}

#[test]
fn one_blob_remains_for_multiple_committed_references() -> Result {
    let temp = tempfile::tempdir()?;
    let mut db = History::open(temp.path())?;
    let first = db.blobs().put_text([Ok("y".repeat(4_097))])?;
    let second = db.blobs().put_text([Ok("y".repeat(4_097))])?;
    let _hash = match (&first, &second) {
        (StoredText::External { hash: a, .. }, StoredText::External { hash: b, .. }) => {
            assert_eq!(a, b);
            *a
        }
        _ => panic!("expected Blobs"),
    };
    let tx = db.begin()?;
    for number in 1..=2 {
        tx.add_turn("s", number, "user", "assistant")?;
    }
    tx.add_artifact(
        "s",
        1,
        &Artifact {
            call_id: "a".into(),
            kind: ArtifactKind::Tool,
            body: first,
        },
    )?;
    tx.add_artifact(
        "s",
        2,
        &Artifact {
            call_id: "b".into(),
            kind: ArtifactKind::Diff,
            body: second,
        },
    )?;
    tx.commit()?;
    drop(db);
    let db = History::open(temp.path())?;
    assert_eq!(db.page("s", None, 50)?.len(), 2);
    assert_eq!(regular_files(&temp.path().join("blobs")), 1);
    Ok(())
}

fn regular_files(path: &std::path::Path) -> usize {
    fs::read_dir(path)
        .expect("blob directory")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn active_marker_is_preserved_until_writer_releases_it() -> Result {
    let temp = tempfile::tempdir()?;
    let first = History::open(temp.path())?;
    let body = first.blobs().put_text([Ok("z".repeat(4_097))])?;
    let hash = match body {
        StoredText::External { hash, .. } => hash,
        StoredText::Inline(_) => panic!("expected Blob"),
    };
    let second = History::open(temp.path())?;
    assert!(second.blobs().open_verified(hash).is_ok());
    drop(first);
    drop(second);
    let third = History::open(temp.path())?;
    assert!(third.blobs().open_verified(hash).is_err());
    Ok(())
}

#[test]
fn v1_history_migrates_blob_ownership_catalog() -> Result {
    let temp = tempfile::tempdir()?;
    let blob_dir = temp.path().join("blobs");
    fs::create_dir_all(&blob_dir)?;
    let body = "m".repeat(4_097);
    let hash = blake3::hash(body.as_bytes());
    fs::write(blob_dir.join(hash.to_hex().as_str()), body.as_bytes())?;
    let db_path = temp.path().join("history.sqlite3");
    let db = rusqlite::Connection::open(&db_path)?;
    db.execute_batch(
        &("PRAGMA user_version=1;
         CREATE TABLE turns (
             session_id TEXT NOT NULL, turn_no INTEGER NOT NULL CHECK (turn_no > 0),
             user_text TEXT NOT NULL, assistant_text TEXT NOT NULL,
             PRIMARY KEY (session_id, turn_no)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE artifacts (
             session_id TEXT NOT NULL, turn_no INTEGER NOT NULL, call_id TEXT NOT NULL,
             kind TEXT NOT NULL CHECK (kind IN ('tool', 'diff')),
             byte_len INTEGER NOT NULL CHECK (byte_len >= 0), inline_text TEXT,
             blob_hash TEXT, preview TEXT,
             PRIMARY KEY (session_id, turn_no, call_id),
             FOREIGN KEY (session_id, turn_no) REFERENCES turns(session_id, turn_no),
             CHECK (
                 (byte_len <= 4096 AND inline_text IS NOT NULL
                     AND length(CAST(inline_text AS BLOB)) = byte_len
                     AND blob_hash IS NULL AND preview IS NULL)
                 OR
                 (byte_len > 4096 AND inline_text IS NULL AND blob_hash IS NOT NULL
                     AND length(blob_hash) = 64 AND blob_hash NOT GLOB '*[^0-9a-f]*'
                     AND preview IS NOT NULL AND length(CAST(preview AS BLOB)) <= 4096)
             )
         ) STRICT, WITHOUT ROWID;
         INSERT INTO turns VALUES ('legacy', 1, '问', '答');
         INSERT INTO artifacts VALUES (
             'legacy', 1, 'tool', 'tool', 4097, NULL,
             '"
        .to_owned()
            + hash.to_hex().as_str()
            + "', 'mmmmmmmmmm');"),
    )?;
    drop(db);

    let db = History::open(temp.path())?;
    let page = db.page("legacy", None, 10)?;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].artifacts.len(), 1);
    assert!(db.blobs().open_verified(hash).is_ok());
    assert_eq!(
        db.usage_totals(UsageScope::Session("legacy"))?
            .request_count,
        0
    );
    Ok(())
}

#[test]
fn usage_snapshots_upsert_once_page_by_scope_and_aggregate_unknowns() -> Result {
    let temp = tempfile::tempdir()?;
    let mut db = History::open(temp.path())?;
    {
        let tx = db.begin()?;
        tx.add_turn("session", 1, "问", "答")?;
        tx.add_turn("session", 2, "问", "答")?;

        let first = usage("request-1", 4, 15);
        assert_eq!(
            tx.upsert_usage("session", "task-1", 1, &first)?,
            UsageWrite::Inserted
        );
        assert_eq!(
            tx.upsert_usage("session", "task-1", 1, &usage("request-1", 4, 15))?,
            UsageWrite::Duplicate
        );
        assert!(matches!(
            tx.upsert_usage("session", "task-other", 1, &usage("request-1", 5, 15)),
            Err(HistoryError::UsageIdentity)
        ));
        assert_eq!(
            tx.upsert_usage("session", "task-1", 1, &usage("request-1", 5, 15))?,
            UsageWrite::Updated
        );
        assert!(matches!(
            tx.upsert_usage("session", "task-1", 1, &usage("request-1", 3, 15)),
            Err(HistoryError::UsageRegressed("output_tokens"))
        ));
        tx.upsert_usage("session", "task-2", 2, &usage("request-2", 2, 8))?;
        tx.commit()?;
    }

    let reader = History::read_only(temp.path())?;
    let newest = reader.usage_page(UsageScope::Session("session"), None, 1)?;
    assert!(newest[0].prefix_changes.is_none());
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].usage.request_id, "request-2");
    let older = reader.usage_page(UsageScope::Session("session"), Some(newest[0].sequence), 10)?;
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].usage.request_id, "request-1");
    assert_eq!(older[0].usage.output_tokens, Some(5));
    assert_eq!(
        older[0]
            .usage
            .cost
            .as_ref()
            .and_then(|cost| cost.display_cost.as_deref()),
        Some("0.0002765")
    );
    assert_eq!(
        reader
            .usage_page(UsageScope::Task("task-1"), None, 10)?
            .len(),
        1
    );
    assert_eq!(
        reader
            .usage_page(
                UsageScope::Turn {
                    session_id: "session",
                    turn_no: 2,
                },
                None,
                10,
            )?
            .len(),
        1
    );

    let session_totals = reader.usage_totals(UsageScope::Session("session"))?;
    assert_eq!(session_totals.request_count, 2);
    assert_eq!(session_totals.input_tokens, Some(23));
    assert_eq!(session_totals.output_tokens, Some(7));
    assert_eq!(session_totals.uncached_tokens, Some(13));
    assert_eq!(
        reader
            .usage_totals(UsageScope::Task("task-1"))?
            .request_count,
        1
    );
    assert_eq!(
        reader
            .usage_totals(UsageScope::Turn {
                session_id: "session",
                turn_no: 1,
            })?
            .request_count,
        1
    );

    let mut writer = History::open(temp.path())?;
    let tx = writer.begin()?;
    tx.upsert_usage("session", "task-2", 2, &usage("request-3", 1, 7))?;
    drop(tx);
    assert_eq!(
        writer
            .usage_totals(UsageScope::Session("session"))?
            .request_count,
        2
    );
    Ok(())
}

#[test]
fn v2_history_migrates_usage_snapshot_catalog() -> Result {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("history.sqlite3");
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch(
        "PRAGMA user_version=2;
         CREATE TABLE turns (
             session_id TEXT NOT NULL, turn_no INTEGER NOT NULL,
             user_text TEXT NOT NULL, assistant_text TEXT NOT NULL,
             PRIMARY KEY (session_id, turn_no)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE blob_refs (
             blob_hash TEXT NOT NULL, owner_kind TEXT NOT NULL, owner_key TEXT NOT NULL,
             PRIMARY KEY (blob_hash, owner_kind, owner_key)
         ) STRICT, WITHOUT ROWID;",
    )?;
    drop(db);

    let history = History::open(temp.path())?;
    assert_eq!(
        history
            .usage_totals(UsageScope::Session("session"))?
            .request_count,
        0
    );
    Ok(())
}

#[test]
fn missing_usage_fields_do_not_turn_unknown_aggregates_into_zero() -> Result {
    let temp = tempfile::tempdir()?;
    let mut db = History::open(temp.path())?;
    let mut incomplete = usage("request-unknown", 1, 10);
    incomplete.cache_read_tokens = None;
    let tx = db.begin()?;
    tx.add_turn("session", 1, "问", "答")?;
    tx.upsert_usage("session", "task", 1, &incomplete)?;
    tx.commit()?;

    let totals = db.usage_totals(UsageScope::Session("session"))?;
    assert_eq!(totals.request_count, 1);
    assert_eq!(totals.input_tokens, Some(10));
    assert_eq!(totals.output_tokens, Some(1));
    assert_eq!(totals.cache_read_tokens, None);
    Ok(())
}
