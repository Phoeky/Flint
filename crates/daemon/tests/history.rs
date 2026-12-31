use flint_daemon::SessionHistory;
use flint_protocol::{
    ArtifactKind, BackendError, HistoryBody, HistoryPage, HistoryQuery, InlineText,
};
use flint_storage::{Artifact, History, StoredText};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;

fn query(before: Option<u32>, limit: u32) -> Vec<u8> {
    serde_json::to_vec(&HistoryQuery {
        session_id: "会话".into(),
        before,
        limit,
    })
    .expect("query")
}

#[test]
fn session_history_is_scoped_paged_and_never_opens_external_bodies() -> Test {
    let dir = tempfile::tempdir()?;
    let mut db = History::open(dir.path())?;
    let external = db.blobs().put_text([Ok("大".repeat(2048))])?;
    let StoredText::External { hash, .. } = &external else {
        panic!("expected external")
    };
    let path = dir.path().join("blobs").join(hash.to_hex().as_str());
    let batch = db.begin()?;
    batch.add_turn("其他", 1, "隔离", "内容")?;
    for number in [1, 3, 8] {
        batch.add_turn("会话", number, "问题", "回答")?;
    }
    batch.add_artifact(
        "会话",
        8,
        &Artifact {
            call_id: "a".into(),
            kind: ArtifactKind::Diff,
            body: external,
        },
    )?;
    batch.add_artifact(
        "会话",
        8,
        &Artifact {
            call_id: "b".into(),
            kind: ArtifactKind::Tool,
            body: StoredText::Inline(InlineText::try_from("中文".to_owned())?),
        },
    )?;
    batch.commit()?;
    // Removing just the isolated file makes accidental lazy-body reads fail.
    std::fs::remove_file(path)?;
    let service = SessionHistory::bind(dir.path(), "会话")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    for request in [
        query(None, 0),
        query(None, 101),
        query(Some(0), 1),
        serde_json::to_vec(&json!({"session_id":"其他","before":null,"limit":1}))?,
        serde_json::to_vec(
            &json!({"session_id":"会话","limit":1,"before":null,"command":"unexpected"}),
        )?,
        vec![b' '; 1025],
        b"invalid".to_vec(),
    ] {
        assert!(matches!(
            runtime.block_on(service.query(&request)),
            Err(BackendError::Rejected { .. })
        ));
    }
    let response = runtime
        .block_on(service.query(&query(None, 2)))
        .expect("first");
    let first: HistoryPage = serde_json::from_slice(&response)?;
    assert_eq!(first.session_id, "会话");
    assert_eq!(first.next_before, Some(3));
    assert_eq!(first.turns.len(), 2);
    let newest = &first.turns[0];
    assert_eq!(newest.number, 8);
    assert_eq!(newest.assistant_text, "回答");
    assert_eq!(newest.task_id, None);
    assert_eq!(newest.turn_id, None);
    assert!(
        matches!(&newest.artifacts[0].body, HistoryBody::External{blob} if blob.bytes.0 == 6144 && blob.preview.as_str().len() <=4096)
    );
    assert!(
        matches!(&newest.artifacts[1].body, HistoryBody::Inline{text} if text.as_str()=="中文")
    );
    let response = runtime
        .block_on(service.query(&query(first.next_before, 2)))
        .expect("next");
    let next: HistoryPage = serde_json::from_slice(&response)?;
    assert_eq!(next.turns.len(), 1);
    assert_eq!(next.turns[0].number, 1);
    assert_eq!(next.next_before, None);
    // The already open reader must see future commits, not cache entire histories.
    let batch = db.begin()?;
    batch.add_turn("会话", 9, "后续", "新内容")?;
    batch.commit()?;
    let response = runtime
        .block_on(service.query(&query(None, 1)))
        .expect("new");
    let latest: HistoryPage = serde_json::from_slice(&response)?;
    assert_eq!(latest.turns[0].number, 9);
    runtime.block_on(service.shutdown())?;
    Ok(())
}

#[tokio::test]
async fn missing_private_store_returns_a_fixed_error_without_creating_a_database() -> Test {
    let dir = tempfile::tempdir()?;
    let service = SessionHistory::bind(dir.path(), "会话")?;
    let error = service
        .query(&query(None, 50))
        .await
        .expect_err("missing history");
    assert!(matches!(error, BackendError::Unavailable { .. }));
    assert!(!dir.path().join("history.sqlite3").exists());
    service.shutdown().await?;
    Ok(())
}

#[test]
fn oversized_page_is_rejected_whole_and_a_smaller_page_can_retry() -> Test {
    let dir = tempfile::tempdir()?;
    let mut db = History::open(dir.path())?;
    let batch = db.begin()?;
    batch.add_turn("会话", 1, "旧问题", &"x".repeat(10 * 1024 * 1024))?;
    batch.add_turn("会话", 2, "新问题", "新回答")?;
    batch.commit()?;
    drop(db);
    let service = SessionHistory::bind(dir.path(), "会话")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    assert!(matches!(
        runtime.block_on(service.query(&query(None, 2))),
        Err(BackendError::Rejected { .. })
    ));
    let response = runtime
        .block_on(service.query(&query(None, 1)))
        .expect("smaller page after rejection");
    let page: HistoryPage = serde_json::from_slice(&response)?;
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].number, 2);
    assert_eq!(page.turns[0].assistant_text, "新回答");
    assert_eq!(page.next_before, Some(2));
    assert!(matches!(
        runtime.block_on(service.query(&query(page.next_before, 1))),
        Err(BackendError::Rejected { .. })
    ));
    runtime.block_on(service.shutdown())?;
    Ok(())
}
