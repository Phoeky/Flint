use flint_storage::{History, SnapshotFile, SnapshotRecord, StoredBytes};
use std::{
    error::Error,
    fs,
    io::{Cursor, Read},
};

type Result = std::result::Result<(), Box<dyn Error>>;

fn record(snapshot_id: &str, files: Vec<SnapshotFile>) -> SnapshotRecord {
    SnapshotRecord {
        snapshot_id: snapshot_id.into(),
        session_id: "session-1".into(),
        task_id: "task-1".into(),
        turn_id: "turn-1".into(),
        operation_fingerprint: [7; 32],
        created_at_ms: 1234,
        files,
    }
}

#[test]
fn binary_snapshots_round_trip_and_keep_external_bytes_owned() -> Result {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("项目");
    fs::create_dir(&workspace)?;
    let target = workspace.join("blob.bin");
    let bytes = (0..100_000).map(|n| (n % 251) as u8).collect::<Vec<_>>();
    let mut history = History::open(temp.path())?;
    let content = history.blobs().put_reader(Cursor::new(&bytes))?;
    let (expected_hash, length) = match &content {
        StoredBytes::External { hash, bytes } => (*hash, *bytes),
        StoredBytes::Inline(_) => return Err("large snapshot was not externalized".into()),
    };
    let snapshot = record(
        "snap-1",
        vec![SnapshotFile {
            path: target.to_str().ok_or("non-UTF-8 fixture path")?.into(),
            existed: true,
            read_only: false,
            content,
        }],
    );
    assert_eq!(length, bytes.len() as u64);
    let tx = history.begin()?;
    tx.add_snapshot(&snapshot)?;
    tx.commit()?;
    drop(history);

    let history = History::open(temp.path())?;
    let stored = history.snapshot("snap-1")?.ok_or("missing snapshot")?;
    assert_eq!(stored, snapshot);
    let mut restored = Vec::new();
    history
        .blobs()
        .open_verified(expected_hash)?
        .read_to_end(&mut restored)?;
    assert_eq!(restored, bytes);
    Ok(())
}

#[test]
fn absent_file_and_empty_existing_file_remain_distinct() -> Result {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace)?;
    let absent = workspace.join("new.txt");
    let empty = workspace.join("empty.txt");
    let mut history = History::open(temp.path())?;
    let snapshot = record(
        "snap-empty",
        vec![
            SnapshotFile {
                path: absent.to_str().ok_or("non-UTF-8 fixture path")?.into(),
                existed: false,
                read_only: false,
                content: StoredBytes::Inline(Vec::new()),
            },
            SnapshotFile {
                path: empty.to_str().ok_or("non-UTF-8 fixture path")?.into(),
                existed: true,
                read_only: true,
                content: StoredBytes::Inline(Vec::new()),
            },
        ],
    );
    let tx = history.begin()?;
    tx.add_snapshot(&snapshot)?;
    tx.commit()?;
    assert_eq!(history.snapshot("snap-empty")?, Some(snapshot));
    Ok(())
}

#[test]
fn snapshot_savepoint_rolls_back_rows_and_blob_references() -> Result {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace)?;
    let mut history = History::open(temp.path())?;
    let body = vec![0x55; 8192];
    let content = history.blobs().put_reader(Cursor::new(&body))?;
    let StoredBytes::External { hash, .. } = content else {
        return Err("large fixture was not externalized".into());
    };
    let path = workspace.join("duplicate.bin");
    let path = path.to_str().ok_or("non-UTF-8 fixture path")?.to_owned();
    let snapshot = record(
        "snap-invalid",
        vec![
            SnapshotFile {
                path: path.clone(),
                existed: true,
                read_only: false,
                content: StoredBytes::External {
                    hash,
                    bytes: body.len() as u64,
                },
            },
            SnapshotFile {
                path,
                existed: false,
                read_only: false,
                content: StoredBytes::Inline(Vec::new()),
            },
        ],
    );
    let tx = history.begin()?;
    assert!(tx.add_snapshot(&snapshot).is_err());
    tx.commit()?;
    drop(history);

    let history = History::open(temp.path())?;
    assert!(history.snapshot("snap-invalid")?.is_none());
    assert!(history.blobs().open_verified(hash).is_err());
    Ok(())
}

#[test]
fn unconfirmed_audit_does_not_need_the_snapshot_body_or_infer_a_result() -> Result {
    let root = tempfile::tempdir()?;
    let file = root.path().join("大文件.bin");
    let original = vec![0x55; 4097];
    fs::write(&file, &original)?;
    let mut history = History::open(root.path())?;
    let content = history.blobs().put_reader(Cursor::new(original))?;
    let StoredBytes::External { hash, .. } = content else {
        return Err("expected external snapshot".into());
    };
    let batch = history.begin()?;
    batch.add_snapshot(&record(
        "pending",
        vec![SnapshotFile {
            path: fs::canonicalize(&file)?.display().to_string(),
            existed: true,
            read_only: false,
            content,
        }],
    ))?;
    batch.commit()?;
    {
        let _intent = history.begin_native_effect("pending", "write", "write_file", None)?;
        fs::write(&file, b"changed")?;
    }
    drop(history);
    let body = root.path().join("blobs").join(hash.to_hex().as_str());
    let detached = root.path().join("detached");
    fs::rename(&body, &detached)?;
    let reader = History::read_only(root.path())?;
    assert!(reader.blobs().open_verified(hash).is_err());
    let evidence = reader
        .unconfirmed_native_effect("session-1", "task-1")?
        .ok_or("missing evidence")?;
    assert_eq!(evidence.snapshot_id, "pending");
    fs::rename(detached, body)?;
    assert!(reader.unconfirmed_native_effect("session-1", "task-1")? == Some(evidence));
    assert_eq!(fs::read(file)?, b"changed");
    Ok(())
}
